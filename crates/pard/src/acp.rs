//! The ACP side: the only module that names the protocol crate's types.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CloseSessionRequest, CloseSessionResponse, InitializeRequest,
    InitializeResponse, LoadSessionRequest, LoadSessionResponse, McpServer, Meta,
    NewSessionRequest, NewSessionResponse, SessionCapabilities, SessionCloseCapabilities,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue,
    SessionConfigSelectOption, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse,
};
use agent_client_protocol::{Agent, Error, ErrorCode, Stdio, on_receive_request};
use pard_model::catalog::{Catalog, CatalogError};
use tokio::sync::Mutex;

use crate::store::{Session, Store, StoreError};

/// What one pard process serves: the catalog, the log folder and the open sessions.
#[derive(Debug)]
pub struct Pard {
    catalog: Catalog,
    store: Store,
    first_model: Option<String>,
    sessions: HashMap<String, Session>,
}

impl Pard {
    /// A server over `catalog` and `store`; `first_model` is `PARD_MODEL`, a new session's model.
    #[must_use]
    pub fn new(catalog: Catalog, store: Store, first_model: Option<String>) -> Self {
        Self {
            catalog,
            store,
            first_model,
            sessions: HashMap::new(),
        }
    }

    fn offered(&self) -> Vec<(String, String)> {
        self.catalog
            .keyed()
            .flat_map(|p| {
                p.models
                    .iter()
                    .map(move |m| (format!("{}/{}", p.id, m.id), m.name.clone()))
            })
            .collect()
    }

    fn options(&self, current: &str) -> Vec<SessionConfigOption> {
        let choices: Vec<_> = self
            .offered()
            .into_iter()
            .map(|(id, name)| SessionConfigSelectOption::new(id, name))
            .collect();
        vec![
            SessionConfigOption::select("model", "Model", current.to_owned(), choices)
                .category(SessionConfigOptionCategory::Model),
        ]
    }

    fn new_session(&mut self, req: NewSessionRequest) -> Result<NewSessionResponse, Error> {
        refuse_mcp(&req.mcp_servers)?;
        let offered = self.offered();
        let model = match &self.first_model {
            Some(m) => {
                let (provider, _) = self.catalog.model(m).map_err(|e| catalog_error(&e))?;
                if !offered.iter().any(|(id, _)| id == m) {
                    return Err(auth(&format!("{} is not set", provider.key_env)));
                }
                m.clone()
            }
            None => offered
                .first()
                .map(|(id, _)| id.clone())
                .ok_or_else(|| auth("no provider key is set"))?,
        };
        let preamble = preamble(&req.cwd, req.meta.as_ref());
        let session = self
            .store
            .create(req.cwd, model, preamble)
            .map_err(|e| store_error(&e))?;
        let id = session.id().to_owned();
        let options = self.options(session.model());
        self.sessions.insert(id.clone(), session);
        Ok(NewSessionResponse::new(id).config_options(options))
    }

    fn load_session(&mut self, req: &LoadSessionRequest) -> Result<LoadSessionResponse, Error> {
        refuse_mcp(&req.mcp_servers)?;
        let session = self
            .store
            .load(&req.session_id.0)
            .map_err(|e| store_error(&e))?;
        let options = self.options(session.model());
        self.sessions.insert(session.id().to_owned(), session);
        Ok(LoadSessionResponse::new().config_options(options))
    }

    fn set_option(
        &mut self,
        req: SetSessionConfigOptionRequest,
    ) -> Result<SetSessionConfigOptionResponse, Error> {
        let SessionConfigOptionValue::ValueId { value } = req.value else {
            return Err(invalid("the model option takes a model id"));
        };
        if &*req.config_id.0 != "model" {
            return Err(invalid(&format!("no option {}", req.config_id.0)));
        }
        let model = value.0.to_string();
        if !self.offered().iter().any(|(id, _)| *id == model) {
            return Err(invalid(&format!("no model {model} with its key set")));
        }
        let session = self
            .sessions
            .get_mut(&*req.session_id.0)
            .ok_or_else(|| invalid(&format!("no open session {}", req.session_id.0)))?;
        session.set_model(model).map_err(|e| store_error(&e))?;
        let current = session.model().to_owned();
        Ok(SetSessionConfigOptionResponse::new(self.options(&current)))
    }
}

/// Serves ACP on stdin and stdout until the client closes them.
///
/// # Errors
///
/// The connection fails.
pub async fn serve(pard: Pard) -> Result<(), Error> {
    let pard = Arc::new(Mutex::new(pard));
    let (new, load, set, close) = (pard.clone(), pard.clone(), pard.clone(), pard);
    Agent
        .v1()
        .name("pard")
        .on_receive_request(
            async |_: InitializeRequest, responder, _| {
                let sessions = SessionCapabilities::new().close(SessionCloseCapabilities::new());
                responder.respond(
                    InitializeResponse::new(ProtocolVersion::V1).agent_capabilities(
                        AgentCapabilities::new()
                            .load_session(true)
                            .session_capabilities(sessions),
                    ),
                )
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |req: NewSessionRequest, responder, _| {
                responder.respond_with_result(new.lock().await.new_session(req))
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |req: LoadSessionRequest, responder, _| {
                responder.respond_with_result(load.lock().await.load_session(&req))
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |req: SetSessionConfigOptionRequest, responder, _| {
                responder.respond_with_result(set.lock().await.set_option(req))
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |req: CloseSessionRequest, responder, _| {
                close.lock().await.sessions.remove(&*req.session_id.0);
                responder.respond(CloseSessionResponse::new())
            },
            on_receive_request!(),
        )
        .connect_to(Stdio::new())
        .await
}

fn refuse_mcp(servers: &[McpServer]) -> Result<(), Error> {
    if servers.is_empty() {
        Ok(())
    } else {
        Err(invalid(
            "pard: MCP servers are not supported: pard has no MCP client",
        ))
    }
}

fn preamble(cwd: &Path, meta: Option<&Meta>) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut text = format!(
        "Folder: {}\nPlatform: {}\nDate: {}\n",
        cwd.display(),
        std::env::consts::OS,
        date(secs / 86_400)
    );
    if let Ok(agents) = fs::read_to_string(cwd.join("AGENTS.md")) {
        text.push_str("\nAGENTS.md:\n");
        text.push_str(&agents);
    }
    let instructions = meta
        .and_then(|m| m.get("pard"))
        .and_then(|p| p.get("instructions"))
        .and_then(|i| i.as_str());
    if let Some(instructions) = instructions {
        text.push('\n');
        text.push_str(instructions);
    }
    text
}

fn date(days: u64) -> String {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn invalid(message: &str) -> Error {
    Error::new(ErrorCode::INVALID_PARAMS, message)
}

fn auth(message: &str) -> Error {
    Error::new(ErrorCode::AUTH_REQUIRED, format!("pard: auth: {message}"))
}

fn catalog_error(e: &CatalogError) -> Error {
    invalid(&format!("pard: {e}"))
}

fn store_error(e: &StoreError) -> Error {
    match e {
        StoreError::BadId(_) | StoreError::Unknown(_) => invalid(&format!("pard: {e}")),
        StoreError::Corrupt(_) | StoreError::Io(_) => {
            Error::new(ErrorCode::INTERNAL_ERROR, format!("pard: {e}"))
        }
    }
}
