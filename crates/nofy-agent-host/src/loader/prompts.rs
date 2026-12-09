//! Bounded in-process prompt renderer for HTTP previews and actual model prompts.
use super::*;
use nofy_agent_modules::prompt::{
    DocumentPromptFactory, PromptDocument, PromptPreview, PromptVariables,
    render_document_cancellable, validate_syntax,
};
use nofy_agent_runtime::{Error, Prompt, RunContext, registry::*};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::Write,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub const PROTOCOL: &str = "nofy.prompt-render/v1";
const SLOTS: usize = 2;
const MAX_DOCUMENT: usize = 2 * 1024 * 1024;
const MAX_INPUT: usize = 4 * 1024 * 1024;
const MAX_OUTPUT: usize = 16 * 1024 * 1024;
const RENDER_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptRequest {
    pub document: PromptDocument,
    #[serde(default)]
    pub variables: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub tools: Vec<String>,
}

#[derive(Serialize)]
pub struct PromptStatus {
    pub protocol: &'static str,
    pub slots: usize,
    pub in_flight: usize,
    pub started: u64,
    pub helper_bound: bool,
    pub stopping: bool,
}

struct Count {
    bytes: usize,
    max: usize,
}
impl Write for Count {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.bytes.saturating_add(bytes.len()) > self.max {
            return Err(std::io::Error::other("prompt data exceeds its byte limit"));
        }
        self.bytes += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn bounded(value: &impl Serialize, max: usize) -> std::result::Result<(), Error> {
    serde_json::to_writer(Count { bytes: 0, max }, value)
        .map_err(|_| Error::Composition("prompt data exceeds its byte limit".into()))
}
fn validate_document(document: &PromptDocument) -> std::result::Result<(), Error> {
    bounded(document, MAX_DOCUMENT)?;
    validate_syntax(document)
}
impl PromptRequest {
    fn validate(&self) -> std::result::Result<(), Error> {
        validate_document(&self.document)?;
        bounded(&self.variables, 65536)?;
        if self
            .variables
            .keys()
            .any(|name| matches!(name.as_str(), "tools" | "tool_names"))
        {
            return Err(Error::Composition(
                "runtime cannot override the tool view".into(),
            ));
        }
        let mut names = std::collections::BTreeSet::new();
        if self.tools.len() > 1024 || self.tools.iter().map(String::len).sum::<usize>() > 65536 {
            return Err(Error::Composition(
                "prompt tool view exceeds its limits".into(),
            ));
        }
        for name in &self.tools {
            nofy_tool::protocol::ToolId::new(name)
                .map_err(|_| Error::Composition("invalid prompt tool name".into()))?;
            if !names.insert(name) {
                return Err(Error::Composition("duplicate prompt tool name".into()));
            }
        }
        bounded(self, MAX_INPUT)
    }
}

pub(super) struct PromptFactory(pub Loader);
impl ModuleFactory for PromptFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        let mut descriptor = DocumentPromptFactory.descriptor();
        descriptor.revision = format!("{}:{PROTOCOL}", descriptor.revision);
        if let Some(obj) = descriptor.config_schema.as_object_mut() {
            obj.insert(
                "description".into(),
                serde_json::json!(
                    "Bounded in-process document prompt: 2 MiB definition, 4096 template tokens, 1 MiB emitted output"
                ),
            );
        }
        descriptor
    }
    fn build(
        &self,
        config: &serde_json::Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> std::result::Result<ModuleInstance, Error> {
        let document: PromptDocument = serde_json::from_value(config.clone())
            .map_err(|e| Error::Composition(e.to_string()))?;
        validate_document(&document)?;
        Ok(ModuleInstance::Prompt(Arc::new(HostPrompt {
            loader: self.0.clone(),
            document,
        })))
    }
}

struct HostPrompt {
    loader: Loader,
    document: PromptDocument,
}
#[async_trait::async_trait]
impl Prompt for HostPrompt {
    async fn render(
        &self,
        context: &RunContext,
        tools: &[String],
    ) -> std::result::Result<String, Error> {
        let variables = context
            .capabilities
            .get::<PromptVariables>()
            .map(|v| v.0.clone())
            .unwrap_or_default();
        self.loader
            .render_prompt(
                PromptRequest {
                    document: self.document.clone(),
                    variables,
                    tools: tools.to_vec(),
                },
                context.cancel.clone(),
                None,
            )
            .await
            .map(|preview| preview.text)
            .map_err(|error| match error {
                HostError::Runtime(error) => error,
                other => Error::Composition(other.to_string()),
            })
    }
}

impl Loader {
    pub fn prompt_status(&self) -> PromptStatus {
        PromptStatus {
            protocol: PROTOCOL,
            slots: SLOTS,
            in_flight: SLOTS - self.prompt_work.available_permits(),
            started: self
                .prompt_started
                .load(std::sync::atomic::Ordering::Relaxed),
            helper_bound: self.helper_ready(),
            stopping: self.acquisition_stop.is_cancelled(),
        }
    }

    pub(crate) async fn render_prompt(
        &self,
        request: PromptRequest,
        cancel: CancellationToken,
        management: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
    ) -> Result<PromptPreview> {
        if self.acquisition_stop.is_cancelled() {
            return Err(HostError::Unavailable(
                "prompt renderer is shutting down".into(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(HostError::Unavailable("prompt rendering cancelled".into()));
        }
        request.validate()?;
        let permit = tokio::select! {
            biased;
            _ = self.acquisition_stop.cancelled() => {
                return Err(HostError::Unavailable("prompt renderer is shutting down".into()));
            }
            _ = cancel.cancelled() => {
                return Err(HostError::Unavailable("prompt rendering cancelled".into()));
            }
            permit = self.prompt_work.clone().acquire_owned() => {
                permit.map_err(storage::unavailable)?
            }
        };
        let loader = self.clone();
        // Dropping the caller must not release either permit while the blocking
        // render task is still executing.
        tokio::spawn(async move {
            let _admission = (permit, management);
            if loader.acquisition_stop.is_cancelled() || cancel.is_cancelled() {
                return Err(HostError::Unavailable(
                    "prompt rendering cancelled or host is shutting down".into(),
                ));
            }
            loader
                .prompt_started
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let task_cancel = cancel_flag.clone();
            let mut task = tokio::task::spawn_blocking(move || -> Result<PromptPreview> {
                let preview = render_document_cancellable(
                    &request.document,
                    &PromptVariables(request.variables),
                    &request.tools,
                    task_cancel,
                )?;
                bounded(&preview, MAX_OUTPUT)?;
                Ok(preview)
            });
            tokio::select! {
                biased;
                _ = loader.acquisition_stop.cancelled() => {
                    cancel_flag.store(true, Ordering::Relaxed);
                    let _ = task.await;
                    Err(HostError::Unavailable(
                        "prompt rendering cancelled or host is shutting down".into(),
                    ))
                }
                _ = cancel.cancelled() => {
                    cancel_flag.store(true, Ordering::Relaxed);
                    let _ = task.await;
                    Err(HostError::Unavailable(
                        "prompt rendering cancelled or host is shutting down".into(),
                    ))
                }
                _ = tokio::time::sleep(RENDER_TIMEOUT) => {
                    cancel_flag.store(true, Ordering::Relaxed);
                    let _ = task.await;
                    Err(HostError::Unavailable(
                        "prompt renderer exceeded its deadline".into(),
                    ))
                }
                result = &mut task => {
                    result.map_err(storage::unavailable)?
                }
            }
        })
        .await
        .map_err(storage::unavailable)?
    }

    pub(crate) async fn drain_prompt_workers(&self) -> Result<()> {
        let _idle = self
            .prompt_work
            .clone()
            .acquire_many_owned(SLOTS as u32)
            .await
            .map_err(storage::unavailable)?;
        Ok(())
    }
}
