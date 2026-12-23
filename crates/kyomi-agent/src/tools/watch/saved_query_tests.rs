// SPDX-License-Identifier: AGPL-3.0-or-later

//! The two forms of a saved query in the tools that accept them (KYO-1037).

use serde_json::{Value, json};

use super::*;
use crate::anthropic::AnthropicClient;
use crate::gemini::GeminiProvider;
use crate::openai::OpenAIProvider;
use crate::tools::copilot::UpdateWatchCopilotTool;
use crate::types::Tool;

fn tools() -> [Box<dyn AgentTool>; 3] {
    [
        Box::new(CreateWatchTool),
        Box::new(UpdateWatchTool),
        Box::new(UpdateWatchCopilotTool),
    ]
}

#[test]
fn every_tool_takes_sql_and_mcp_queries_and_every_provider_is_told_so() {
    for tool in tools() {
        let parameters = tool.parameters_schema();
        let items = parameters["properties"]["queries"]["items"].clone();
        let forms = items["anyOf"].as_array().expect("two forms");
        assert_eq!(forms.len(), 2, "{}", tool.name());
        assert!(forms[0]["properties"]["sql"].is_object(), "{}", tool.name());
        assert_eq!(forms[1]["required"], json!(["comment", "mcp", "tool"]));
        assert_eq!(forms[1]["properties"]["arguments"]["type"], "object");

        let definitions = [Tool {
            name: tool.name().into(),
            description: tool.description().into(),
            parameters,
        }];
        let sent: [Value; 3] = [
            AnthropicClient::convert_tools_to_anthropic(&definitions)[0]["input_schema"].clone(),
            OpenAIProvider::convert_tools_to_openai(&definitions)[0]["function"]["parameters"]
                .clone(),
            GeminiProvider::convert_tools_to_gemini(&definitions).expect("declarations")
                ["functionDeclarations"][0]["parameters"]
                .clone(),
        ];
        for schema in sent {
            assert_eq!(schema["properties"]["queries"]["items"], items, "{}", tool.name());
        }
    }
}

#[tokio::test]
async fn an_entry_that_is_both_forms_is_refused() {
    let pool = sqlx::sqlite::SqlitePool::connect_lazy("sqlite::memory:").expect("pool");
    let ctx = crate::test_support::build_ctx(kyomi_core::DbPool::Sqlite(pool));
    let queries = json!([{"comment": "c", "sql": "SELECT 1", "mcp": "tracker", "tool": "list"}]);
    let arguments = [
        json!({"name": "watch", "prompt": "p", "schedule": "0 9 * * *", "mode": "alert",
               "verified_no_duplicates": true, "queries": queries}),
        json!({"watch_id": "w", "queries": queries}),
        json!({"summary": "s", "queries": queries}),
    ];
    for (tool, arguments) in tools().iter().zip(arguments) {
        let result = tool.execute(arguments, &ctx).await.expect("a result");
        let result: Value = serde_json::from_str(&result).expect("JSON");
        assert_eq!(result["success"], false, "{}: {result}", tool.name());
        assert!(
            result.to_string().contains("has both `sql` and `mcp`"),
            "{}: {result}",
            tool.name()
        );
    }
}
