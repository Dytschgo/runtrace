//! Shared MCP protocol definitions used by both the hub (`runtrace mcp serve`) and the agent (`runtrace-agent mcp`).
//! Keeping these in one module guarantees tool lists, schemas, resources and prompts never drift.
use anyhow::Result;
use serde_json::{Value, json};

pub const TOOLS: &[(&str, &str)] = &[
    ("analytics_overview", "overview"),
    ("usage_by_hour", "activity/hourly"),
    ("usage_by_model", "models"),
    ("usage_by_project", "usage/projects"),
    ("usage_by_machine", "usage/machines"),
    ("quota_current", "quota/current"),
    ("quota_live", "quota/live"),
    ("quota_history", "quota/windows"),
    ("quota_waste", "quota/resets"),
    ("list_projects", "projects"),
    ("get_project", "projects"),
    ("list_threads", "threads"),
    ("get_thread", "threads"),
    ("get_thread_timeline", "timeline"),
    ("thread_cost", "cost/thread"),
    ("list_model_turns", "model-turns"),
    ("get_agent_tree", "agents"),
    ("list_tool_calls", "tool-calls"),
    ("search_conversations", "search"),
    ("compare_runs", "compare/threads"),
    ("compare_models", "models"),
    ("compare_projects", "usage/projects"),
    ("data_quality_report", "data-quality"),
    ("storage_statistics", "storage"),
];

pub const BUDGET_TOOLS: &[(&str, &str, &str)] = &[
    (
        "can_i_spend",
        "can-i-spend",
        "Before an expensive step, supply your provider, session ID and estimated spend. Proceed only if allowed; on denial tell the user why and stop or request a smaller step. After allowed work, call report_spend with the reservation ID and actual usage, or release_spend if work never started. Requires a running Runtrace service.",
    ),
    (
        "report_spend",
        "report-spend",
        "Replace a reservation with actual spend. Report all estimated units.",
    ),
    (
        "release_spend",
        "release",
        "Release a reservation for work that never ran.",
    ),
];

pub const PROMPTS: &[&str] = &[
    "analyse-my-day",
    "analyse-my-week",
    "compare-model-efficiency",
    "analyse-subagent-behaviour",
    "find-unused-quota",
    "review-project-usage",
    "investigate-failed-runs",
    "identify-data-quality-gaps",
];

pub const RESOURCES: &[&str] = &[
    "overview",
    "projects",
    "quota/current",
    "quota/resets",
    "data-quality",
];

pub const RESOURCE_TEMPLATES: &[&str] = &[
    "projects/{project_id}",
    "threads/{thread_id}",
    "agents/{agent_run_id}",
];

pub fn supports_cursor(name: &str) -> bool {
    matches!(
        name,
        "projects" | "threads" | "tool-calls" | "agents" | "model-turns" | "search" | "timeline"
    )
}

pub fn schema() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{"include_content":{"type":"boolean"},"limit":{"type":"integer","minimum":1,"maximum":500},"offset":{"type":"integer","minimum":0,"maximum":1000000},"cursor":{"type":"string","description":"For list tools, pass start or the returned next_cursor. Do not combine with a nonzero offset."},"project":{"type":"string"},"model":{"type":"string"},"provider":{"type":"string","enum":["openai","anthropic","xai","meta","google","qwen","other"]},"harness":{"type":"string","maxLength":64,"description":"Agent program that ran it, as T3 names it: codex, claudeAgent, grok..."},"instance":{"type":"string"},"since":{"type":"string","format":"date-time"},"until":{"type":"string","format":"date-time"},"q":{"type":"string","maxLength":500},"id":{"type":"string"}}})
}

fn compare_schema() -> Value {
    let id = json!({"type":"string","minLength":1});
    let computer = json!({"type":"string","description":"The run's instance_id, needed only when several computers have a run with this id."});
    json!({"type":"object","additionalProperties":false,"required":["id","other"],"properties":{
        "id":id,"other":id,"instance":computer,"other_instance":computer
    }})
}

pub fn budget_schema(name: &str) -> Value {
    let amount = json!({"type":"object","additionalProperties":false,"minProperties":1,"properties":{
        "tokens":{"type":"integer","minimum":0,"maximum":1000000000000u64},
        "usd":{"type":"number","minimum":0,"maximum":1000000000},
        "quota_pct":{"type":"number","minimum":0,"maximum":100}
    }});
    let id = json!({"type":"string","format":"uuid"});
    let text = json!({"type":"string","minLength":1,"maxLength":256});
    match name {
        "can_i_spend" => {
            json!({"type":"object","additionalProperties":false,"required":["provider","estimate"],"properties":{
                "provider":text,"agent":text,"estimate":amount,"model":text,"thread_id":text,"session_id":text,"purpose":text
            }})
        }
        "report_spend" => {
            json!({"type":"object","additionalProperties":false,"required":["reservation_id","actual"],"properties":{
                "reservation_id":id,"actual":amount,"record_id":{"type":"string","pattern":"^[0-9a-f]{64}$"}
            }})
        }
        _ => {
            json!({"type":"object","additionalProperties":false,"required":["reservation_id"],"properties":{"reservation_id":id}})
        }
    }
}

pub fn is_local_method(method: &str) -> bool {
    matches!(
        method,
        "initialize"
            | "ping"
            | "tools/list"
            | "resources/list"
            | "resources/templates/list"
            | "prompts/list"
            | "prompts/get"
    )
}

/// Answers protocol and discovery methods that need no database or hub round trip.
/// Returns `None` for methods that must be answered by the hub (`tools/call`, `resources/read`).
pub fn local_reply(request: &Value) -> Option<Result<Value>> {
    let params = &request["params"];
    match request["method"].as_str().unwrap_or("") {
        "initialize" => Some(Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}, "resources": {}, "prompts": {}},
            "serverInfo": {"name": "t3-usage-intelligence", "version": "0.1.0"},
            "instructions": "Redacted analytics and spend reservations. Null means unavailable. Only proceed with a spend when allowed is true."
        }))),
        "ping" => Some(Ok(json!({}))),
        "tools/list" => {
            let mut tools: Vec<_> = TOOLS
                .iter()
                .map(|(name, op)| {
                    let mut input = schema();
                    if !supports_cursor(op) {
                        input["properties"].as_object_mut().unwrap().remove("cursor");
                    }
                    let description = if *name == "compare_runs" {
                        input = compare_schema();
                        "Two runs side by side: uncached and cached input, output, cost, working time, tool calls by name and estimated file reads, with the second run minus the first. A run is one whole conversation; list_threads gives the ids. A null change means a run is not fully recorded."
                    } else if *name == "thread_cost" {
                        input["required"] = json!(["id"]);
                        "Estimated model token costs for a thread, with model turns, tools and run retries. Supply the thread id."
                    } else {
                        "Read-only redacted T3 usage. Missing telemetry is null. Up to 500 rows."
                    };
                    json!({"name": name, "description": description, "inputSchema": input})
                })
                .collect();
            tools.extend(BUDGET_TOOLS.iter().map(|(name, _, description)| {
                json!({"name": name, "description": description, "inputSchema": budget_schema(name)})
            }));
            Some(Ok(json!({"tools": tools})))
        }
        "resources/list" => Some(Ok(json!({
            "resources": RESOURCES
                .iter()
                .map(|x| json!({"uri": format!("t3analytics://{x}"), "name": x, "mimeType": "application/json"}))
                .collect::<Vec<_>>()
        }))),
        "resources/templates/list" => Some(Ok(json!({
            "resourceTemplates": RESOURCE_TEMPLATES
                .iter()
                .map(|x| json!({"uriTemplate": format!("t3analytics://{x}"), "name": x, "mimeType": "application/json"}))
                .collect::<Vec<_>>()
        }))),
        "prompts/list" => Some(Ok(json!({
            "prompts": PROMPTS
                .iter()
                .map(|n| json!({"name": n, "description": "Analyse observed usage with explicit telemetry gaps"}))
                .collect::<Vec<_>>()
        }))),
        "prompts/get" => {
            let name = params["name"].as_str().unwrap_or("");
            if !PROMPTS.contains(&name) {
                return Some(Err(anyhow::anyhow!("Unknown prompt")));
            }
            Some(Ok(json!({
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!("Perform {name} using analytics tools. State range/timezone. Treat null as unknown. Distinguish complete quota windows. Behavioural proxies are not quality measurements.")
                    }
                }]
            })))
        }
        "tools/call" | "resources/read" => None,
        _ => Some(Err(anyhow::anyhow!("Unsupported method"))),
    }
}

pub fn envelope(id: &Value, result: Result<Value>) -> Value {
    match result {
        Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": v}),
        Err(_) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32602, "message": "Invalid request. See the tool schema for valid arguments."}
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_schema_and_local_methods() {
        assert_eq!(schema()["additionalProperties"], false);
        assert_eq!(TOOLS.len(), 24);
        assert_eq!(BUDGET_TOOLS.len(), 3);
        let listed = local_reply(&json!({"method": "tools/list"}))
            .unwrap()
            .unwrap();
        let tools = listed["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 27);
        let compare = tools.iter().find(|t| t["name"] == "compare_runs").unwrap();
        assert_eq!(compare["inputSchema"]["required"], json!(["id", "other"]));
        let thread_cost = tools.iter().find(|t| t["name"] == "thread_cost").unwrap();
        assert_eq!(thread_cost["inputSchema"]["required"], json!(["id"]));
        assert!(local_reply(&json!({"method": "tools/call"})).is_none());
        assert!(local_reply(&json!({"method": "resources/read"})).is_none());
        assert!(
            local_reply(&json!({"method": "unknown/method"}))
                .unwrap()
                .is_err()
        );
    }
}
