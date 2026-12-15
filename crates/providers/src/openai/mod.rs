pub mod provider;

pub struct OpenAiProvider {
    api_key: secrecy::SecretString,
    model: String,
    base_url: String,
    provider_name: String,
    client: &'static reqwest::Client,
    stream_transport: chelix_config::schema::ProviderStreamTransport,
    wire_api: chelix_config::schema::WireApi,
    tool_mode: chelix_config::ToolMode,
    /// Configured input modalities, tool support and reasoning settings.
    model_metadata: Option<chelix_common::ModelMetadata>,
    /// Complete reasoning state after an effort has been selected.
    reasoning_request: Option<chelix_common::ReasoningRequestState>,
}
