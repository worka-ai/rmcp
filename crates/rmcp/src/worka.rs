use std::sync::OnceLock;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::{
    Peer, RoleServer,
    model::{ClientResult, CustomRequest, ServerRequest},
    service::RequestContext,
};

/// What a pack sends to call a tool of a pack it depends on.
///
/// One operation, whoever answers it: a pack's records, its mail and a third
/// party's pack are all a pack calling a pack, and a call that took a shorter
/// path would be a call somebody forgot to check.
pub const PACK_CALL: &str = "worka/pack.call";

/// Typed Worka broker client carried over the pack's existing MCP connection.
#[derive(Default)]
pub struct WorkaClient {
    peer: OnceLock<Peer<RoleServer>>,
    /// How many requests this call has already made, so the next one is
    /// nested under it rather than colliding with it.
    requests: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for WorkaClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkaClient")
            .field("bound", &self.peer.get().is_some())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkaInvocationMeta {
    pub invocation_id: String,
    pub invocation_capability: String,
}

impl WorkaInvocationMeta {
    pub fn from_context(context: &RequestContext<RoleServer>) -> Result<Self> {
        let invocation_id = context
            .meta
            .0
            .get("invocation_id")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("Worka MCP request metadata is missing invocation_id"))?;
        let invocation_capability = context
            .meta
            .0
            .get("invocation_capability")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow!("Worka MCP request metadata is missing invocation_capability")
            })?;

        Ok(Self {
            invocation_id: invocation_id.to_string(),
            invocation_capability: invocation_capability.to_string(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkaSocketRequest {
    pub invocation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_invocation_id: Option<String>,
    pub invocation_capability: String,
    pub cap: Option<String>,
    pub op: String,
    pub args: JsonValue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkaSocketResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    pub ok: bool,
    pub value: JsonValue,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Delete,
    Patch,
    Head,
    Options,
    Trace,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkaDatabaseStatement {
    pub sql: String,
    #[serde(default)]
    pub parameters: Vec<JsonValue>,
}

impl WorkaClient {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind this pack-local client to its single, process-lifetime MCP peer.
    pub fn bind(&self, context: &RequestContext<RoleServer>) {
        let _ = self.peer.set(context.peer.clone());
    }

    pub fn invocation(&self, context: &RequestContext<RoleServer>) -> Result<WorkaInvocationMeta> {
        self.bind(context);
        WorkaInvocationMeta::from_context(context)
    }

    /// Calls a tool of a pack this one depends on.
    ///
    /// `tool` is named the way every tool in Worka is named —
    /// `tenant.pack.tool`. Who answers it is Worka's business: a pack it
    /// implements itself, or one running in a container of its own. What is
    /// refused is calling a pack this one never declared a dependency on.
    pub async fn call_pack(
        &self,
        context: &RequestContext<RoleServer>,
        tool: &str,
        params: JsonValue,
    ) -> Result<JsonValue> {
        let meta = self.invocation(context)?;
        self.send_request(WorkaSocketRequest {
            invocation_id: self.next_invocation_id(&meta.invocation_id),
            parent_invocation_id: Some(meta.invocation_id),
            invocation_capability: meta.invocation_capability,
            cap: None,
            op: PACK_CALL.to_string(),
            args: serde_json::json!({"tool": tool, "params": params}),
        })
        .await
    }

    /// Fetches something on the pack's behalf.
    ///
    /// This is the pack's own egress, not a call to another pack: the URL
    /// must be under a domain its manifest declares, and the connection's
    /// secret is put in by Worka rather than by the pack.
    pub async fn http_request(
        &self,
        context: &RequestContext<RoleServer>,
        method: HttpMethod,
        url: &str,
        headers: Option<JsonValue>,
        body: Option<JsonValue>,
    ) -> Result<JsonValue> {
        let meta = self.invocation(context)?;
        self.send_request(WorkaSocketRequest {
            invocation_id: self.next_invocation_id(&meta.invocation_id),
            parent_invocation_id: Some(meta.invocation_id),
            invocation_capability: meta.invocation_capability,
            cap: None,
            op: "http.request".to_string(),
            args: serde_json::json!({
                "method": method,
                "url": url,
                "headers": headers.unwrap_or_else(|| serde_json::json!({})),
                "body": body,
            }),
        })
        .await
    }

    /// The pack's own records, through `worka.db`.
    pub fn db(&self) -> WorkaDatabase<'_> {
        WorkaDatabase { client: self }
    }

    /// The next id for a request this call makes, nested under the call's own.
    fn next_invocation_id(&self, parent: &str) -> String {
        format!(
            "{parent}.{}",
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
    }

    pub async fn send_request(&self, request: WorkaSocketRequest) -> Result<JsonValue> {
        let peer = self
            .peer
            .get()
            .ok_or_else(|| anyhow!("WorkaClient is not bound to an MCP request context"))?;
        let method = request.op.clone();
        let expected_invocation_id = request.invocation_id.clone();
        let result = peer
            .send_request(ServerRequest::CustomRequest(CustomRequest::new(
                method,
                Some(serde_json::to_value(request)?),
            )))
            .await?;
        let ClientResult::CustomResult(result) = result else {
            return Err(anyhow!("Worka broker returned a non-custom MCP result"));
        };
        let response: WorkaSocketResponse = result.result_as()?;
        if response.invocation_id.as_deref() != Some(expected_invocation_id.as_str()) {
            return Err(anyhow!(
                "Worka response invocation_id mismatch: expected {}, got {:?}",
                expected_invocation_id,
                response.invocation_id
            ));
        }
        if response.ok {
            Ok(response.value)
        } else {
            Err(anyhow!(response.error.unwrap_or_else(|| {
                "Unknown Worka broker error".to_string()
            })))
        }
    }
}

/// A pack's own records, as `worka.db` keeps them.
///
/// One database per pack per workspace. A pack that keeps several kinds of
/// record gives them several tables, in the one schema, as it would anywhere
/// else. Which database this is comes from who is asking, so nothing here
/// names one.
pub struct WorkaDatabase<'a> {
    client: &'a WorkaClient,
}

impl WorkaDatabase<'_> {
    /// Installs the tables this pack keeps its records in.
    ///
    /// Installing the same shape again changes nothing, which is what a pack
    /// does every time it is installed.
    pub async fn schema(
        &self,
        context: &RequestContext<RoleServer>,
        sql: &str,
    ) -> Result<JsonValue> {
        self.client
            .call_pack(context, "worka.db.schema", serde_json::json!({"sql": sql}))
            .await
    }

    /// Writes one statement.
    pub async fn execute(
        &self,
        context: &RequestContext<RoleServer>,
        sql: &str,
        parameters: Vec<JsonValue>,
    ) -> Result<JsonValue> {
        self.client
            .call_pack(
                context,
                "worka.db.execute",
                serde_json::json!({"statement": {"sql": sql, "parameters": parameters}}),
            )
            .await
    }

    /// Writes several statements as one unit: all of them, or none.
    pub async fn batch(
        &self,
        context: &RequestContext<RoleServer>,
        statements: Vec<WorkaDatabaseStatement>,
    ) -> Result<JsonValue> {
        self.client
            .call_pack(
                context,
                "worka.db.batch",
                serde_json::json!({"statements": statements}),
            )
            .await
    }

    /// Reads rows: `{"columns": [...], "rows": [[...], ...]}`.
    pub async fn query(
        &self,
        context: &RequestContext<RoleServer>,
        sql: &str,
        parameters: Vec<JsonValue>,
    ) -> Result<JsonValue> {
        self.client
            .call_pack(
                context,
                "worka.db.query",
                serde_json::json!({"statement": {"sql": sql, "parameters": parameters}}),
            )
            .await
    }
}
