//! Tool calls whose `Err` includes a failure that the tool itself reported.
//!
//! rmcp's `call_tool` answers `Ok` for a tool that failed, with `is_error`
//! set in the result, so a test that only unwraps that would go on.

use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::{Peer, RoleClient};

pub trait TryCallTool {
    /// Make the call that `params` describes. Returns the tool's result, or
    /// what the protocol or the tool reported as an error.
    async fn try_call_tool(&self, params: CallToolRequestParams) -> Result<CallToolResult, String>;
}

impl TryCallTool for Peer<RoleClient> {
    async fn try_call_tool(&self, params: CallToolRequestParams) -> Result<CallToolResult, String> {
        let tool = params.name.clone();
        let result = self
            .call_tool(params)
            .await
            .map_err(|e| format!("{tool}: {e}"))?;
        if result.is_error == Some(true) {
            return Err(format!("{tool} reported an error: {:?}", result.content));
        }
        Ok(result)
    }
}
