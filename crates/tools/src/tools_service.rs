use std::{path::PathBuf, process::Stdio, sync::Arc, time::Duration};

use {
    chelix_config_service::ConfigService,
    chelix_protocol::{
        CreateToolsServiceTerminalRequest, CreateToolsServiceTerminalResponse, EditFileRequest,
        EditFileResponse, ExecuteCommandRequest, ExecuteCommandResponse, ListDirectoryRequest,
        ListDirectoryResponse, MultieditFileRequest, MultieditFileResponse, OverwriteFileRequest,
        OverwriteFileResponse, ProcessRequest, ProcessResponse, ReadFileRequest, ReadFileResponse,
        ReadMediaRequest, ReadMediaResponse, ReadTerminalOutputRequest, ReadTerminalOutputResponse,
        RipgrepRequest, RipgrepResponse, TOOLS_SERVICE_BINARY_ENV, TOOLS_SERVICE_EDIT_FILE_PATH,
        TOOLS_SERVICE_EXECUTE_COMMAND_PATH, TOOLS_SERVICE_HEALTH_PATH,
        TOOLS_SERVICE_LIST_DIRECTORY_PATH, TOOLS_SERVICE_MULTIEDIT_FILE_PATH,
        TOOLS_SERVICE_OVERWRITE_FILE_PATH, TOOLS_SERVICE_PROCESS_PATH,
        TOOLS_SERVICE_PROTOCOL_VERSION, TOOLS_SERVICE_READ_FILE_PATH,
        TOOLS_SERVICE_READ_MEDIA_PATH, TOOLS_SERVICE_READ_TERMINAL_OUTPUT_PATH,
        TOOLS_SERVICE_RIPGREP_PATH, TOOLS_SERVICE_TERMINAL_WS_PATH, TOOLS_SERVICE_TERMINALS_PATH,
        TOOLS_SERVICE_TOOL_CALL_TERMINAL_WS_PATH, ToolsServiceError, ToolsServiceHealth,
        ToolsServiceInstanceInfo, ToolsServiceReady, ToolsServiceTerminalAttachQuery,
        ToolsServiceTerminalInfo, ToolsServiceTerminalsResponse,
        ToolsServiceToolCallTerminalAttachQuery,
    },
    secrecy::ExposeSecret,
    serde::{Serialize, de::DeserializeOwned},
    tokio::{
        io::{AsyncBufReadExt, BufReader},
        process::{Child, Command},
        sync::{Mutex, OnceCell},
    },
    tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue},
    tracing::{info, warn},
};

use crate::{
    command::EnvVarProvider,
    error::{Error, Result},
    sandbox::{ExecEnv, SandboxRouter, ToolsServiceEndpoint, ToolsServiceInstance},
};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const EXECUTE_COMMAND_RESPONSE_GRACE: Duration = Duration::from_secs(10);
const RIPGREP_RESPONSE_GRACE: Duration = Duration::from_secs(10);

#[derive(Debug)]
enum ToolsServiceCallError {
    Unavailable(Error),
    Tool(Error),
}

impl ToolsServiceCallError {
    fn into_error(self) -> Error {
        match self {
            Self::Unavailable(error) | Self::Tool(error) => error,
        }
    }
}

/// Concrete client for the versioned `chelix-tools-service` HTTP API.
///
/// This is the single transport boundary for all managed tool calls. It owns
/// endpoint selection, authentication, request recovery, and HTTP timeouts.
pub struct ManagedToolsService {
    router: Arc<SandboxRouter>,
    runtime: ManagedToolsRuntime,
    client: reqwest::Client,
    env_provider: OnceCell<Arc<dyn EnvVarProvider>>,
}

enum ManagedToolsRuntime {
    Host(Box<HostToolsService>),
    Sandbox,
    #[cfg(test)]
    Fixed(ToolsServiceEndpoint),
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTerminals {
    pub instance_id: String,
    pub terminals: Vec<ToolsServiceTerminalInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedSessionTerminal {
    pub instance_id: String,
    pub terminal: ToolsServiceTerminalInfo,
}

impl ManagedToolsService {
    pub async fn start(
        router: Arc<SandboxRouter>,
        config_service: ConfigService,
    ) -> Result<Arc<Self>> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .build()?;
        let runtime = if router.enabled() {
            info!(
                backend = %router.backend_id(),
                "managed tools service will run only inside sandbox containers"
            );
            ManagedToolsRuntime::Sandbox
        } else {
            ManagedToolsRuntime::Host(Box::new(
                HostToolsService::start(&client, config_service).await?,
            ))
        };
        Ok(Arc::new(Self {
            router,
            runtime,
            client,
            env_provider: OnceCell::new(),
        }))
    }

    pub fn set_env_provider(&self, provider: Arc<dyn EnvVarProvider>) -> Result<()> {
        self.env_provider.set(provider).map_err(|_| {
            Error::message("managed tools service environment provider was already initialized")
        })
    }

    async fn terminal_environment(&self) -> Result<Vec<chelix_protocol::ToolsServiceEnvVar>> {
        let provider = self.env_provider.get().ok_or_else(|| {
            Error::message("managed tools service environment provider is not initialized")
        })?;
        provider
            .get_env_vars()
            .await
            .map_err(|error| {
                Error::message(format!("failed to load terminal environment: {error}"))
            })?
            .into_iter()
            .map(|variable| {
                Ok(chelix_protocol::ToolsServiceEnvVar {
                    key: variable.key,
                    value: variable.value.expose_secret().to_owned(),
                    secret: variable.secret,
                })
            })
            .collect()
    }

    pub(crate) async fn current_terminal_secret_values(&self) -> Result<Vec<String>> {
        Ok(self
            .terminal_environment()
            .await?
            .into_iter()
            .filter(|variable| variable.secret)
            .map(|variable| variable.value)
            .collect())
    }

    async fn endpoint_for(&self, session_key: &str) -> Result<(ToolsServiceEndpoint, bool)> {
        match &self.runtime {
            ManagedToolsRuntime::Host(host) => Ok((host.endpoint(), false)),
            ManagedToolsRuntime::Sandbox => match self.router.resolve_env(session_key).await? {
                ExecEnv::Sandbox { backend, id } => {
                    Ok((backend.tools_service_endpoint(&id).await?, true))
                },
                ExecEnv::Host => Err(Error::message(
                    "sandbox tools service unexpectedly resolved to the host environment",
                )),
            },
            #[cfg(test)]
            ManagedToolsRuntime::Fixed(endpoint) => Ok((endpoint.clone(), false)),
        }
    }

    async fn existing_instances(&self) -> Result<Vec<ToolsServiceInstance>> {
        match &self.runtime {
            ManagedToolsRuntime::Host(host) => Ok(vec![ToolsServiceInstance {
                id: "host".into(),
                label: "Host".into(),
                endpoint: host.endpoint(),
            }]),
            ManagedToolsRuntime::Sandbox => self.router.tools_service_instances().await,
            #[cfg(test)]
            ManagedToolsRuntime::Fixed(endpoint) => Ok(vec![ToolsServiceInstance {
                id: "fixed".into(),
                label: "Fixed test service".into(),
                endpoint: endpoint.clone(),
            }]),
        }
    }

    async fn existing_instance(&self, instance_id: &str) -> Result<ToolsServiceInstance> {
        self.existing_instances()
            .await?
            .into_iter()
            .find(|instance| instance.id == instance_id)
            .ok_or_else(|| {
                Error::message(format!("tools service instance not found: {instance_id}"))
            })
    }

    async fn instance_for_session(&self, session_key: &str) -> Result<ToolsServiceInstance> {
        let (endpoint, _) = self.endpoint_for(session_key).await?;
        let mut matches = self
            .existing_instances()
            .await?
            .into_iter()
            .filter(|instance| {
                instance.endpoint.base_url == endpoint.base_url
                    && instance.endpoint.token == endpoint.token
            });
        let instance = matches.next().ok_or_else(|| {
            Error::message(format!(
                "resolved tools service instance is not registered for session {session_key:?}"
            ))
        })?;
        if matches.next().is_some() {
            return Err(Error::message(format!(
                "multiple tools service instances match session {session_key:?}"
            )));
        }
        Ok(instance)
    }

    async fn post_tool<Request, Response>(
        &self,
        endpoint: &ToolsServiceEndpoint,
        path: &str,
        request: &Request,
        timeout: Duration,
    ) -> std::result::Result<Response, ToolsServiceCallError>
    where
        Request: Serialize + Sync + ?Sized,
        Response: DeserializeOwned,
    {
        let response = self
            .client
            .post(format!("{}{path}", endpoint.base_url))
            .bearer_auth(&endpoint.token)
            .json(request)
            .timeout(timeout)
            .send()
            .await
            .map_err(Error::from)
            .map_err(ToolsServiceCallError::Unavailable)?;
        let status = response.status();
        if status.is_success() {
            return response
                .json::<Response>()
                .await
                .map_err(Error::from)
                .map_err(ToolsServiceCallError::Unavailable);
        }

        let error = response
            .json::<ToolsServiceError>()
            .await
            .map(|body| body.error)
            .unwrap_or_else(|decode_error| {
                format!("tools service returned {status}; error body decode failed: {decode_error}")
            });
        let error = Error::message(error);
        if status == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
            Err(ToolsServiceCallError::Tool(error))
        } else {
            Err(ToolsServiceCallError::Unavailable(error))
        }
    }

    async fn get_tool<Response>(
        &self,
        endpoint: &ToolsServiceEndpoint,
        path: &str,
        timeout: Duration,
    ) -> Result<Response>
    where
        Response: DeserializeOwned,
    {
        let response = self
            .client
            .get(format!("{}{path}", endpoint.base_url))
            .bearer_auth(&endpoint.token)
            .timeout(timeout)
            .send()
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(response.json::<Response>().await?);
        }
        let error = response
            .json::<ToolsServiceError>()
            .await
            .map(|body| body.error)
            .unwrap_or_else(|decode_error| {
                format!("tools service returned {status}; error body decode failed: {decode_error}")
            });
        Err(Error::message(error))
    }

    async fn call_tool<Request, Response>(
        &self,
        session_key: &str,
        path: &str,
        request: &Request,
        timeout: Duration,
    ) -> Result<Response>
    where
        Request: Serialize + Sync + ?Sized,
        Response: DeserializeOwned,
    {
        let (endpoint, sandboxed) = self.endpoint_for(session_key).await?;
        match self.post_tool(&endpoint, path, request, timeout).await {
            Ok(result) => Ok(result),
            Err(ToolsServiceCallError::Unavailable(error)) if sandboxed => {
                warn!(
                    session = session_key,
                    base_url = %endpoint.base_url,
                    %error,
                    "sandbox tools service call failed, re-preparing runtime and retrying once"
                );
                let (recovered_endpoint, recovered_sandboxed) =
                    self.endpoint_for(session_key).await?;
                if !recovered_sandboxed {
                    return Err(Error::message(format!(
                        "sandbox tools service recovery for session {session_key:?} resolved to the host environment"
                    )));
                }
                self.post_tool(&recovered_endpoint, path, request, timeout)
                    .await
                    .map_err(ToolsServiceCallError::into_error)
            },
            Err(error) => Err(error.into_error()),
        }
    }

    pub async fn list_directory(
        &self,
        session_key: &str,
        request: ListDirectoryRequest,
    ) -> Result<ListDirectoryResponse> {
        self.call_tool(
            session_key,
            TOOLS_SERVICE_LIST_DIRECTORY_PATH,
            &request,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
    }

    pub async fn edit_file(
        &self,
        session_key: &str,
        request: EditFileRequest,
    ) -> Result<EditFileResponse> {
        self.call_tool(
            session_key,
            TOOLS_SERVICE_EDIT_FILE_PATH,
            &request,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
    }

    pub async fn multiedit_file(
        &self,
        session_key: &str,
        request: MultieditFileRequest,
    ) -> Result<MultieditFileResponse> {
        self.call_tool(
            session_key,
            TOOLS_SERVICE_MULTIEDIT_FILE_PATH,
            &request,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
    }

    pub async fn read_file(
        &self,
        session_key: &str,
        request: ReadFileRequest,
    ) -> Result<ReadFileResponse> {
        self.call_tool(
            session_key,
            TOOLS_SERVICE_READ_FILE_PATH,
            &request,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
    }

    pub async fn overwrite_file(
        &self,
        session_key: &str,
        request: OverwriteFileRequest,
    ) -> Result<OverwriteFileResponse> {
        self.call_tool(
            session_key,
            TOOLS_SERVICE_OVERWRITE_FILE_PATH,
            &request,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
    }

    pub async fn read_media(
        &self,
        session_key: &str,
        request: ReadMediaRequest,
    ) -> Result<ReadMediaResponse> {
        self.call_tool(
            session_key,
            TOOLS_SERVICE_READ_MEDIA_PATH,
            &request,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
    }

    pub async fn ripgrep(
        &self,
        session_key: &str,
        request: RipgrepRequest,
    ) -> Result<RipgrepResponse> {
        let timeout =
            Duration::from_millis(request.params.timeout_ms).saturating_add(RIPGREP_RESPONSE_GRACE);
        self.call_tool(session_key, TOOLS_SERVICE_RIPGREP_PATH, &request, timeout)
            .await
    }

    pub async fn execute_command(
        &self,
        session_key: &str,
        request: ExecuteCommandRequest,
    ) -> Result<ExecuteCommandResponse> {
        if request.session_key != session_key {
            return Err(Error::message("execute_command session key mismatch"));
        }
        let timeout = Duration::from_millis(request.timeout_millis)
            .saturating_add(EXECUTE_COMMAND_RESPONSE_GRACE);
        self.call_tool(
            session_key,
            TOOLS_SERVICE_EXECUTE_COMMAND_PATH,
            &request,
            timeout,
        )
        .await
    }

    pub async fn read_terminal_output(
        &self,
        session_key: &str,
        request: ReadTerminalOutputRequest,
    ) -> Result<ReadTerminalOutputResponse> {
        if request.session_key != session_key {
            return Err(Error::message("read_terminal_output session key mismatch"));
        }
        self.call_tool(
            session_key,
            TOOLS_SERVICE_READ_TERMINAL_OUTPUT_PATH,
            &request,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
    }

    pub async fn process(
        &self,
        session_key: &str,
        request: ProcessRequest,
    ) -> Result<ProcessResponse> {
        if request.session_key != session_key {
            return Err(Error::message("process session key mismatch"));
        }
        self.call_tool(
            session_key,
            TOOLS_SERVICE_PROCESS_PATH,
            &request,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
    }

    pub async fn terminal_instances(&self) -> Result<Vec<ToolsServiceInstanceInfo>> {
        let instances = self.existing_instances().await?;
        let mut result = Vec::with_capacity(instances.len());
        for instance in instances {
            let response = self
                .get_tool::<ToolsServiceTerminalsResponse>(
                    &instance.endpoint,
                    TOOLS_SERVICE_TERMINALS_PATH,
                    DEFAULT_REQUEST_TIMEOUT,
                )
                .await
                .map_err(|error| {
                    Error::message(format!(
                        "failed to read terminal inventory from tools service {}: {error}",
                        instance.id
                    ))
                })?;
            result.push(ToolsServiceInstanceInfo {
                id: instance.id,
                label: instance.label,
                terminals: response.terminals,
            });
        }
        Ok(result)
    }

    pub async fn session_terminals(&self, session_key: &str) -> Result<SessionTerminals> {
        let instance = self.instance_for_session(session_key).await?;
        let response = self
            .get_tool::<ToolsServiceTerminalsResponse>(
                &instance.endpoint,
                TOOLS_SERVICE_TERMINALS_PATH,
                DEFAULT_REQUEST_TIMEOUT,
            )
            .await?;
        Ok(SessionTerminals {
            instance_id: instance.id,
            terminals: response
                .terminals
                .into_iter()
                .filter(|terminal| terminal.session_key == session_key)
                .collect(),
        })
    }

    pub async fn create_session_terminal(
        &self,
        session_key: &str,
    ) -> Result<CreatedSessionTerminal> {
        let instance = self.instance_for_session(session_key).await?;
        let request = CreateToolsServiceTerminalRequest {
            session_key: session_key.to_owned(),
            env: self.terminal_environment().await?,
        };
        let response: CreateToolsServiceTerminalResponse = self
            .post_tool(
                &instance.endpoint,
                TOOLS_SERVICE_TERMINALS_PATH,
                &request,
                DEFAULT_REQUEST_TIMEOUT,
            )
            .await
            .map_err(ToolsServiceCallError::into_error)?;
        if response.terminal.session_key != session_key {
            return Err(Error::message(format!(
                "tools service returned terminal for session {:?} instead of {:?}",
                response.terminal.session_key, session_key
            )));
        }
        Ok(CreatedSessionTerminal {
            instance_id: instance.id,
            terminal: response.terminal,
        })
    }

    pub async fn create_terminal(
        &self,
        instance_id: &str,
        session_key: &str,
    ) -> Result<CreateToolsServiceTerminalResponse> {
        let instance = self.existing_instance(instance_id).await?;
        let request = CreateToolsServiceTerminalRequest {
            session_key: session_key.to_owned(),
            env: self.terminal_environment().await?,
        };
        self.post_tool(
            &instance.endpoint,
            TOOLS_SERVICE_TERMINALS_PATH,
            &request,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await
        .map_err(ToolsServiceCallError::into_error)
    }

    pub async fn connect_terminal(
        &self,
        instance_id: &str,
        query: &ToolsServiceTerminalAttachQuery,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    > {
        let instance = self.existing_instance(instance_id).await?;
        self.connect_terminal_endpoint(&instance, TOOLS_SERVICE_TERMINAL_WS_PATH, &[
            ("id", query.id.as_str()),
            ("sessionKey", query.session_key.as_str()),
        ])
        .await
    }

    pub async fn connect_tool_call_terminal(
        &self,
        session_key: &str,
        query: &ToolsServiceToolCallTerminalAttachQuery,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    > {
        if query.session_key != session_key {
            return Err(Error::message("tool call terminal session key mismatch"));
        }
        let instance = self.instance_for_session(session_key).await?;
        self.connect_terminal_endpoint(&instance, TOOLS_SERVICE_TOOL_CALL_TERMINAL_WS_PATH, &[
            ("toolCallId", query.tool_call_id.as_str()),
            ("sessionKey", query.session_key.as_str()),
        ])
        .await
    }

    async fn connect_terminal_endpoint(
        &self,
        instance: &ToolsServiceInstance,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    > {
        let mut url = url::Url::parse(&instance.endpoint.base_url)?;
        let websocket_scheme = match url.scheme() {
            "http" => "ws",
            "https" => "wss",
            scheme => {
                return Err(Error::message(format!(
                    "unsupported tools service URL scheme: {scheme}"
                )));
            },
        };
        url.set_scheme(websocket_scheme)
            .map_err(|_| Error::message("failed to set tools service WebSocket scheme"))?;
        url.set_path(path);
        url.query_pairs_mut().extend_pairs(query.iter().copied());
        let mut request = url.as_str().into_client_request().map_err(|error| {
            Error::message(format!("invalid tools service WebSocket request: {error}"))
        })?;
        request.headers_mut().insert(
            tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", instance.endpoint.token)).map_err(
                |error| Error::message(format!("invalid tools service auth header: {error}")),
            )?,
        );
        let (socket, _) = tokio_tungstenite::connect_async(request)
            .await
            .map_err(|error| {
                Error::message(format!("tools service terminal connection failed: {error}"))
            })?;
        Ok(socket)
    }

    #[cfg(test)]
    pub(crate) fn for_test(endpoint: ToolsServiceEndpoint) -> Result<Arc<Self>> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(1))
            .build()?;
        Ok(Arc::new(Self {
            router: Arc::new(SandboxRouter::disabled()),
            runtime: ManagedToolsRuntime::Fixed(endpoint),
            client,
            env_provider: OnceCell::new(),
        }))
    }
}

struct HostToolsService {
    endpoint: ToolsServiceEndpoint,
    _child: Mutex<Child>,
}

impl HostToolsService {
    async fn start(client: &reqwest::Client, config_service: ConfigService) -> Result<Self> {
        let binary = resolve_host_binary()?;
        Self::start_with_binary(client, binary, config_service).await
    }

    async fn start_with_binary(
        client: &reqwest::Client,
        binary: PathBuf,
        config_service: ConfigService,
    ) -> Result<Self> {
        let working_dir = chelix_config::home_dir()
            .ok_or_else(|| Error::message("cannot resolve host tools service working directory"))?;
        let terminal_size = config_service
            .read(|config| config.tools.execute_command.terminal_size)
            .await
            .map_err(|error| {
                Error::external("failed to read tools.execute_command.terminal_size", error)
            })?
            .ok_or_else(|| Error::message("tools.execute_command.terminal_size is required"))?;
        let mut child = Command::new(&binary)
            .arg("--shutdown-on-stdin-eof")
            .arg("--working-dir")
            .arg(&working_dir)
            .arg("--terminal-cols")
            .arg(terminal_size.cols.to_string())
            .arg("--terminal-rows")
            .arg(terminal_size.rows.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                Error::message(format!(
                    "failed to start tools service {}: {error}",
                    binary.display()
                ))
            })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::message("tools service stdout pipe missing"))?;
        let mut lines = BufReader::new(stdout).lines();
        let ready_line = tokio::time::timeout(STARTUP_TIMEOUT, lines.next_line())
            .await
            .map_err(|_| Error::message("timed out waiting for tools service startup message"))??
            .ok_or_else(|| Error::message("tools service exited before startup message"))?;
        let ready: ToolsServiceReady = serde_json::from_str(&ready_line).map_err(|error| {
            Error::message(format!(
                "invalid tools service startup message: {error}; line={ready_line:?}"
            ))
        })?;
        if ready.protocol_version != TOOLS_SERVICE_PROTOCOL_VERSION {
            return Err(Error::message(format!(
                "tools service protocol mismatch: expected {}, got {}",
                TOOLS_SERVICE_PROTOCOL_VERSION, ready.protocol_version
            )));
        }
        if ready.token.is_empty() {
            return Err(Error::message("tools service returned an empty auth token"));
        }
        let endpoint = ToolsServiceEndpoint {
            base_url: format!("http://127.0.0.1:{}", ready.port),
            token: ready.token,
        };
        verify_health(client, &endpoint).await?;
        info!(
            binary = %binary.display(),
            port = ready.port,
            "managed host tools service started"
        );

        Ok(Self {
            endpoint,
            _child: Mutex::new(child),
        })
    }

    fn endpoint(&self) -> ToolsServiceEndpoint {
        self.endpoint.clone()
    }
}

async fn verify_health(client: &reqwest::Client, endpoint: &ToolsServiceEndpoint) -> Result<()> {
    let response = client
        .get(format!(
            "{}{}",
            endpoint.base_url, TOOLS_SERVICE_HEALTH_PATH
        ))
        .bearer_auth(&endpoint.token)
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(Error::message(format!(
            "tools service health check failed with status {}",
            response.status()
        )));
    }
    let health = response.json::<ToolsServiceHealth>().await?;
    if health.protocol_version != TOOLS_SERVICE_PROTOCOL_VERSION {
        return Err(Error::message(format!(
            "tools service health protocol mismatch: expected {}, got {}",
            TOOLS_SERVICE_PROTOCOL_VERSION, health.protocol_version
        )));
    }
    Ok(())
}

fn resolve_host_binary() -> Result<PathBuf> {
    if let Some(path) = non_empty_env_path(TOOLS_SERVICE_BINARY_ENV) {
        return require_file(path, TOOLS_SERVICE_BINARY_ENV);
    }

    if let Ok(current_exe) = std::env::current_exe()
        && let Some(directory) = current_exe.parent()
    {
        let sibling = directory.join("chelix-tools-service");
        if sibling.is_file() {
            return Ok(sibling);
        }
        if directory.file_name().is_some_and(|name| name == "deps")
            && let Some(profile_dir) = directory.parent()
        {
            let development_sibling = profile_dir.join("chelix-tools-service");
            if development_sibling.is_file() {
                return Ok(development_sibling);
            }
        }
    }

    which::which("chelix-tools-service").map_err(|_| {
        Error::message(format!(
            "chelix-tools-service binary not found; install it next to chelix or set {TOOLS_SERVICE_BINARY_ENV}"
        ))
    })
}

fn non_empty_env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn require_file(path: PathBuf, source: &str) -> Result<PathBuf> {
    if path.is_file() {
        Ok(path)
    } else {
        Err(Error::message(format!(
            "{source} points to a missing tools service binary: {}",
            path.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use {
        super::*,
        crate::{
            command::{CommandOptions, CommandOutput, InjectedEnvVar},
            sandbox::{Sandbox, SandboxConfig, SandboxId},
        },
        async_trait::async_trait,
    };

    fn ripgrep_input(pattern: &str) -> chelix_protocol::RipgrepInput {
        serde_json::from_value(serde_json::json!({ "pattern": pattern }))
            .unwrap_or_else(|error| panic!("ripgrep input failed: {error}"))
    }

    fn successful_ripgrep_response() -> String {
        serde_json::json!({
            "result": {
                "tool": "ripgrep",
                "detail": "lines",
                "found": true,
                "timedOut": false,
                "truncated": false,
                "limits": {
                    "maxMatches": 300,
                    "maxFiles": 100,
                    "maxOutputChars": 30000,
                    "timeoutMs": 30000
                },
                "summary": {
                    "filesWithMatches": 1,
                    "matchCount": 1,
                    "elapsed": null
                },
                "matches": [],
                "context": [],
                "exitCode": 0
            }
        })
        .to_string()
    }

    struct EmptyEnvProvider;

    #[async_trait]
    impl EnvVarProvider for EmptyEnvProvider {
        async fn get_env_vars(&self) -> anyhow::Result<Vec<InjectedEnvVar>> {
            Ok(Vec::new())
        }
    }

    fn initialize_empty_environment(service: &ManagedToolsService) {
        service
            .set_env_provider(Arc::new(EmptyEnvProvider))
            .unwrap_or_else(|error| panic!("environment provider setup failed: {error}"));
    }

    struct RecoveringSandbox {
        endpoints: [ToolsServiceEndpoint; 2],
        ensure_ready_calls: AtomicUsize,
    }

    #[async_trait]
    impl Sandbox for RecoveringSandbox {
        fn backend_id(&self) -> crate::sandbox::SandboxBackendId {
            crate::sandbox::SandboxBackendId::Docker
        }

        fn provides_fs_isolation(&self) -> bool {
            true
        }

        async fn ensure_ready(&self, _id: &SandboxId) -> Result<()> {
            self.ensure_ready_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn tools_service_endpoint(&self, _id: &SandboxId) -> Result<ToolsServiceEndpoint> {
            let generation = self
                .ensure_ready_calls
                .load(Ordering::SeqCst)
                .saturating_sub(1)
                .min(1);
            Ok(self.endpoints[generation].clone())
        }

        async fn run_command(
            &self,
            _id: &SandboxId,
            _command: &str,
            _opts: &CommandOptions,
        ) -> Result<CommandOutput> {
            Err(Error::message("command execution is not used by this test"))
        }

        async fn cleanup(&self, _id: &SandboxId) -> Result<()> {
            Ok(())
        }
    }

    #[cfg(unix)]
    async fn test_managed_service(
        endpoints: [ToolsServiceEndpoint; 2],
    ) -> (ManagedToolsService, Arc<RecoveringSandbox>) {
        let backend = Arc::new(RecoveringSandbox {
            endpoints,
            ensure_ready_calls: AtomicUsize::new(0),
        });
        let routed_backend: Arc<dyn Sandbox> = backend.clone();
        let router = Arc::new(
            SandboxRouter::with_backend(
                SandboxConfig::default(),
                routed_backend,
                Some(Arc::new(
                    crate::sandbox::owner::PassthroughSandboxOwnerResolver,
                )),
            )
            .unwrap_or_else(|error| panic!("test sandbox router failed: {error}")),
        );
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|error| panic!("test HTTP client failed: {error}"));
        (
            ManagedToolsService {
                router,
                runtime: ManagedToolsRuntime::Sandbox,
                client,
                env_provider: OnceCell::new(),
            },
            backend,
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_service_start_reads_current_terminal_size() {
        use std::os::unix::fs::PermissionsExt;

        let fixture =
            chelix_agents::test_support::ConfigFixture::new(chelix_config::ChelixConfig::default())
                .await
                .unwrap_or_else(|error| panic!("config fixture failed: {error}"));
        let mut server = mockito::Server::new_async().await;
        let health = server
            .mock("GET", TOOLS_SERVICE_HEALTH_PATH)
            .match_header("authorization", "Bearer host-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(
                "{{\"protocolVersion\":{TOOLS_SERVICE_PROTOCOL_VERSION}}}"
            ))
            .expect(2)
            .create_async()
            .await;
        let port = server
            .url()
            .rsplit_once(':')
            .unwrap_or_else(|| panic!("mock server has no port"))
            .1
            .to_string();
        let directory =
            tempfile::tempdir().unwrap_or_else(|error| panic!("tempdir failed: {error}"));
        let binary = directory.path().join("tools-service");
        std::fs::write(
            &binary,
            format!(
                r#"#!/bin/sh
count=0
if [ -f "${{0}}.count" ]; then count=$(cat "${{0}}.count"); fi
count=$((count + 1))
printf '%s\n' "$count" > "${{0}}.count"
printf '%s\n' "$@" > "${{0}}.${{count}}.args"
printf '{{"protocolVersion":{TOOLS_SERVICE_PROTOCOL_VERSION},"port":{port},"token":"host-token"}}\n'
cat
"#
            ),
        )
        .unwrap_or_else(|error| panic!("test binary write failed: {error}"));
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|error| panic!("test binary permissions failed: {error}"));
        let client = reqwest::Client::new();
        let error = match HostToolsService::start_with_binary(
            &client,
            binary.clone(),
            fixture.service.clone(),
        )
        .await
        {
            Ok(_) => panic!("missing terminal size must refuse startup"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("tools.execute_command.terminal_size is required")
        );
        let mut services = Vec::new();
        for (index, cols, rows) in [(1, 115, 58), (2, 140, 62)] {
            fixture
                .service
                .update(move |config| {
                    config.tools.execute_command.terminal_size =
                        Some(chelix_config::schema::TerminalSizeConfig { cols, rows });
                    Ok(())
                })
                .await
                .unwrap_or_else(|error| panic!("config update failed: {error}"));
            let service = HostToolsService::start_with_binary(
                &client,
                binary.clone(),
                fixture.service.clone(),
            )
            .await
            .unwrap_or_else(|error| panic!("host startup failed: {error}"));
            let flags = std::fs::read_to_string(
                directory.path().join(format!("tools-service.{index}.args")),
            )
            .unwrap_or_else(|error| panic!("flags read failed: {error}"));
            assert!(flags.contains(&format!(
                "--terminal-cols\n{cols}\n--terminal-rows\n{rows}\n"
            )));
            services.push(service);
        }
        health.assert_async().await;
    }

    #[tokio::test]
    async fn sandbox_mode_contains_no_host_service() {
        let fixture =
            chelix_agents::test_support::ConfigFixture::new(chelix_config::ChelixConfig::default())
                .await
                .unwrap_or_else(|error| panic!("config fixture failed: {error}"));
        let backend = Arc::new(RecoveringSandbox {
            endpoints: [
                ToolsServiceEndpoint {
                    base_url: "http://127.0.0.1:1".into(),
                    token: "first".into(),
                },
                ToolsServiceEndpoint {
                    base_url: "http://127.0.0.1:2".into(),
                    token: "second".into(),
                },
            ],
            ensure_ready_calls: AtomicUsize::new(0),
        });
        let routed_backend: Arc<dyn Sandbox> = backend;
        let router = Arc::new(
            SandboxRouter::with_backend(
                SandboxConfig::default(),
                routed_backend,
                Some(Arc::new(
                    crate::sandbox::owner::PassthroughSandboxOwnerResolver,
                )),
            )
            .unwrap_or_else(|error| panic!("test sandbox router failed: {error}")),
        );

        let service = ManagedToolsService::start(router, fixture.service.clone())
            .await
            .unwrap_or_else(|error| panic!("sandbox-only service startup failed: {error}"));

        assert!(matches!(service.runtime, ManagedToolsRuntime::Sandbox));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sandbox_call_recovers_with_fresh_endpoint_and_token() {
        let mut stale_server = mockito::Server::new_async().await;
        let stale_call = stale_server
            .mock("POST", TOOLS_SERVICE_RIPGREP_PATH)
            .match_header("authorization", "Bearer stale-token")
            .with_status(401)
            .with_header("content-type", "application/json")
            .with_body("{\"error\":\"unauthorized\"}")
            .expect(1)
            .create_async()
            .await;
        let mut recovered_server = mockito::Server::new_async().await;
        let recovered_call = recovered_server
            .mock("POST", TOOLS_SERVICE_RIPGREP_PATH)
            .match_header("authorization", "Bearer fresh-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(successful_ripgrep_response())
            .expect(1)
            .create_async()
            .await;
        let (service, backend) = test_managed_service([
            ToolsServiceEndpoint {
                base_url: stale_server.url(),
                token: "stale-token".into(),
            },
            ToolsServiceEndpoint {
                base_url: recovered_server.url(),
                token: "fresh-token".into(),
            },
        ])
        .await;

        let result = service
            .ripgrep("session:recovery", RipgrepRequest {
                params: ripgrep_input("needle"),
            })
            .await
            .unwrap_or_else(|error| panic!("sandbox recovery failed: {error}"));

        assert!(result.result.found);
        assert_eq!(backend.ensure_ready_calls.load(Ordering::SeqCst), 2);
        stale_call.assert_async().await;
        recovered_call.assert_async().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sandbox_tool_error_is_not_retried() {
        let mut server = mockito::Server::new_async().await;
        let tool_error = server
            .mock("POST", TOOLS_SERVICE_RIPGREP_PATH)
            .match_header("authorization", "Bearer tool-token")
            .with_status(422)
            .with_header("content-type", "application/json")
            .with_body("{\"error\":\"invalid pattern\"}")
            .expect(1)
            .create_async()
            .await;
        let endpoint = ToolsServiceEndpoint {
            base_url: server.url(),
            token: "tool-token".into(),
        };
        let (service, backend) = test_managed_service([endpoint.clone(), endpoint]).await;

        let error = match service
            .ripgrep("session:tool-error", RipgrepRequest {
                params: ripgrep_input("["),
            })
            .await
        {
            Ok(_) => panic!("expected tool error"),
            Err(error) => error,
        };

        assert!(error.to_string().contains("invalid pattern"));
        assert_eq!(backend.ensure_ready_calls.load(Ordering::SeqCst), 1);
        tool_error.assert_async().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn list_directory_calls_its_service_endpoint() {
        let mut server = mockito::Server::new_async().await;
        let call = server
            .mock("POST", TOOLS_SERVICE_LIST_DIRECTORY_PATH)
            .match_header("authorization", "Bearer list-token")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "path": "/workspace"
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body("{\"result\":\"src/\\nCargo.toml (1 line)\"}")
            .expect(1)
            .create_async()
            .await;
        let endpoint = ToolsServiceEndpoint {
            base_url: server.url(),
            token: "list-token".into(),
        };
        let (service, backend) = test_managed_service([endpoint.clone(), endpoint]).await;

        let result = service
            .list_directory("session:list", ListDirectoryRequest {
                path: "/workspace".into(),
            })
            .await
            .unwrap_or_else(|error| panic!("list directory call failed: {error}"));

        assert_eq!(result.result, "src/\nCargo.toml (1 line)");
        assert_eq!(backend.ensure_ready_calls.load(Ordering::SeqCst), 1);
        call.assert_async().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_file_calls_its_service_endpoint() {
        let mut server = mockito::Server::new_async().await;
        let call = server
            .mock("POST", TOOLS_SERVICE_READ_FILE_PATH)
            .match_header("authorization", "Bearer read-token")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "filePath": "/workspace/src/main.rs",
                "read": {
                    "offset": 10,
                    "limit": 5
                },
                "includeLineNumbers": false,
                "numberBlankLines": false
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body("{\"result\":\"line 10\\nline 11\"}")
            .expect(1)
            .create_async()
            .await;
        let endpoint = ToolsServiceEndpoint {
            base_url: server.url(),
            token: "read-token".into(),
        };
        let (service, backend) = test_managed_service([endpoint.clone(), endpoint]).await;

        let result = service
            .read_file("session:read", ReadFileRequest {
                file_path: "/workspace/src/main.rs".into(),
                read: chelix_protocol::ReadFileOperation::OffsetLimit(
                    chelix_protocol::ReadFileOffsetLimitOperation {
                        offset: 10,
                        limit: 5,
                    },
                ),
                include_line_numbers: false,
                number_blank_lines: false,
            })
            .await
            .unwrap_or_else(|error| panic!("read file call failed: {error}"));

        assert_eq!(result.result, "line 10\nline 11");
        assert_eq!(backend.ensure_ready_calls.load(Ordering::SeqCst), 1);
        call.assert_async().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_media_calls_its_service_endpoint() {
        let mut server = mockito::Server::new_async().await;
        let call = server
            .mock("POST", TOOLS_SERVICE_READ_MEDIA_PATH)
            .match_header("authorization", "Bearer media-token")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "filePath": "/workspace/image.png"
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({
                    "kind": "image",
                    "filePath": "/workspace/image.png",
                    "mediaType": "image/png",
                    "originalWidth": 1,
                    "originalHeight": 1,
                    "finalWidth": 1,
                    "finalHeight": 1,
                    "wasResized": false,
                    "bytes": 68,
                    "base64": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB"
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let endpoint = ToolsServiceEndpoint {
            base_url: server.url(),
            token: "media-token".into(),
        };
        let (service, backend) = test_managed_service([endpoint.clone(), endpoint]).await;

        let result = service
            .read_media("session:media", ReadMediaRequest {
                file_path: "/workspace/image.png".into(),
                pdf: None,
            })
            .await
            .unwrap_or_else(|error| panic!("read media call failed: {error}"));

        assert_eq!(result, ReadMediaResponse::Image {
            file_path: "/workspace/image.png".into(),
            media_type: "image/png".into(),
            original_width: 1,
            original_height: 1,
            final_width: 1,
            final_height: 1,
            was_resized: false,
            bytes: 68,
            base64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB".into(),
        });
        assert_eq!(backend.ensure_ready_calls.load(Ordering::SeqCst), 1);
        call.assert_async().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_media_preserves_nested_pdf_options_on_the_wire() {
        let mut server = mockito::Server::new_async().await;
        let call = server
            .mock("POST", TOOLS_SERVICE_READ_MEDIA_PATH)
            .match_header("authorization", "Bearer media-token")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "filePath": "/workspace/manual.pdf",
                "pdf": { "pages": "2-4" }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({
                    "kind": "pdf",
                    "filePath": "/workspace/manual.pdf",
                    "totalPages": 12,
                    "pagesReturned": 3,
                    "startPage": 2,
                    "endPage": 4,
                    "truncated": true,
                    "content": "--- Page 2 ---\nBody"
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let endpoint = ToolsServiceEndpoint {
            base_url: server.url(),
            token: "media-token".into(),
        };
        let (service, backend) = test_managed_service([endpoint.clone(), endpoint]).await;

        let result = service
            .read_media("session:media", ReadMediaRequest {
                file_path: "/workspace/manual.pdf".into(),
                pdf: Some(chelix_protocol::ReadMediaPdfOptions {
                    pages: Some("2-4".into()),
                }),
            })
            .await
            .unwrap_or_else(|error| panic!("read media call failed: {error}"));

        assert_eq!(result, ReadMediaResponse::Pdf {
            file_path: "/workspace/manual.pdf".into(),
            total_pages: 12,
            pages_returned: 3,
            start_page: 2,
            end_page: 4,
            truncated: true,
            content: "--- Page 2 ---\nBody".into(),
        });
        assert_eq!(backend.ensure_ready_calls.load(Ordering::SeqCst), 1);
        call.assert_async().await;
    }

    #[tokio::test]
    async fn terminal_inventory_preserves_exact_service_metadata() {
        let mut server = mockito::Server::new_async().await;
        let call = server
            .mock("GET", TOOLS_SERVICE_TERMINALS_PATH)
            .match_header("authorization", "Bearer terminal-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"terminals":[{"id":"terminal-42","sessionKey":"agent:42","running":true,"alive":true}]}"#,
            )
            .expect(1)
            .create_async()
            .await;
        let service = ManagedToolsService::for_test(ToolsServiceEndpoint {
            base_url: server.url(),
            token: "terminal-token".into(),
        })
        .unwrap_or_else(|error| panic!("test service failed: {error}"));

        let instances = service
            .terminal_instances()
            .await
            .unwrap_or_else(|error| panic!("terminal inventory failed: {error}"));

        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].id, "fixed");
        assert_eq!(instances[0].terminals[0].id, "terminal-42");
        assert_eq!(instances[0].terminals[0].session_key, "agent:42");
        assert!(instances[0].terminals[0].running);
        assert!(instances[0].terminals[0].alive);
        call.assert_async().await;
    }

    #[tokio::test]
    async fn terminal_creation_uses_selected_instance_and_explicit_session_key() {
        let mut server = mockito::Server::new_async().await;
        let call = server
            .mock("POST", TOOLS_SERVICE_TERMINALS_PATH)
            .match_header("authorization", "Bearer terminal-token")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "sessionKey": "agent:explicit",
                "env": []
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"terminal":{"id":"terminal-created","sessionKey":"agent:explicit","running":false,"alive":true}}"#,
            )
            .expect(1)
            .create_async()
            .await;
        let service = ManagedToolsService::for_test(ToolsServiceEndpoint {
            base_url: server.url(),
            token: "terminal-token".into(),
        })
        .unwrap_or_else(|error| panic!("test service failed: {error}"));
        initialize_empty_environment(&service);

        let created = service
            .create_terminal("fixed", "agent:explicit")
            .await
            .unwrap_or_else(|error| panic!("terminal creation failed: {error}"));

        assert_eq!(created.terminal.id, "terminal-created");
        assert_eq!(created.terminal.session_key, "agent:explicit");
        assert!(!created.terminal.running);
        assert!(created.terminal.alive);
        call.assert_async().await;
    }

    #[tokio::test]
    async fn session_terminal_inventory_filters_and_returns_resolved_instance() {
        let mut server = mockito::Server::new_async().await;
        let call = server
            .mock("GET", TOOLS_SERVICE_TERMINALS_PATH)
            .match_header("authorization", "Bearer terminal-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"terminals":[{"id":"42","sessionKey":"agent:active","running":true,"alive":true},{"id":"43","sessionKey":"agent:other","running":false,"alive":true}]}"#,
            )
            .expect(1)
            .create_async()
            .await;
        let service = ManagedToolsService::for_test(ToolsServiceEndpoint {
            base_url: server.url(),
            token: "terminal-token".into(),
        })
        .unwrap_or_else(|error| panic!("test service failed: {error}"));

        let session = service
            .session_terminals("agent:active")
            .await
            .unwrap_or_else(|error| panic!("session terminal inventory failed: {error}"));

        assert_eq!(session.instance_id, "fixed");
        assert_eq!(session.terminals.len(), 1);
        assert_eq!(session.terminals[0].id, "42");
        assert!(session.terminals[0].running);
        assert!(session.terminals[0].alive);
        call.assert_async().await;
    }

    #[tokio::test]
    async fn session_terminal_creation_uses_resolved_instance() {
        let mut server = mockito::Server::new_async().await;
        let call = server
            .mock("POST", TOOLS_SERVICE_TERMINALS_PATH)
            .match_header("authorization", "Bearer terminal-token")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "sessionKey": "agent:active",
                "env": []
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"terminal":{"id":"44","sessionKey":"agent:active","running":false,"alive":true}}"#,
            )
            .expect(1)
            .create_async()
            .await;
        let service = ManagedToolsService::for_test(ToolsServiceEndpoint {
            base_url: server.url(),
            token: "terminal-token".into(),
        })
        .unwrap_or_else(|error| panic!("test service failed: {error}"));
        initialize_empty_environment(&service);

        let created = service
            .create_session_terminal("agent:active")
            .await
            .unwrap_or_else(|error| panic!("session terminal creation failed: {error}"));

        assert_eq!(created.instance_id, "fixed");
        assert_eq!(created.terminal.id, "44");
        assert_eq!(created.terminal.session_key, "agent:active");
        call.assert_async().await;
    }

    #[tokio::test]
    async fn terminal_creation_rejects_unknown_instance_without_network_fallback() {
        let service = ManagedToolsService::for_test(ToolsServiceEndpoint {
            base_url: "http://127.0.0.1:1".into(),
            token: "unused".into(),
        })
        .unwrap_or_else(|error| panic!("test service failed: {error}"));

        let error = match service.create_terminal("missing", "agent:explicit").await {
            Ok(terminal) => panic!("unknown instance must fail, got {terminal:?}"),
            Err(error) => error,
        };

        assert!(
            error
                .to_string()
                .contains("tools service instance not found: missing")
        );
    }
}
