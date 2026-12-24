use anyhow::Result;
use serde_json::{Value, json};
use t3ui_core::{
    analytics::{self, Filter},
    storage::Store,
};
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
    ("compare_models", "models"),
    ("compare_projects", "usage/projects"),
    ("data_quality_report", "data-quality"),
    ("storage_statistics", "storage"),
];
pub fn schema() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{"include_content":{"type":"boolean"},"limit":{"type":"integer","minimum":1,"maximum":500},"offset":{"type":"integer","minimum":0,"maximum":1000000},"cursor":{"type":"string","description":"For list tools, pass start or the returned next_cursor. Do not combine with a nonzero offset."},"project":{"type":"string"},"model":{"type":"string"},"provider":{"type":"string","enum":["openai","anthropic","xai","meta","google","qwen","other"]},"harness":{"type":"string","maxLength":64,"description":"Agent program that ran it, as T3 names it: codex, claudeAgent, grokâ€¦"},"instance":{"type":"string"},"since":{"type":"string","format":"date-time"},"until":{"type":"string","format":"date-time"},"q":{"type":"string","maxLength":500},"id":{"type":"string"}}})
}
const BUDGET_TOOLS: &[(&str, &str, &str)] = &[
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

fn budget_schema(name: &str) -> Value {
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
const PROMPTS: &[&str] = &[
    "analyse-my-day",
    "analyse-my-week",
    "compare-model-efficiency",
    "analyse-subagent-behaviour",
    "find-unused-quota",
    "review-project-usage",
    "investigate-failed-runs",
    "identify-data-quality-gaps",
];
pub fn serve_remote(c: &t3ui_core::config::Config) -> Result<()> {
    let local = Store::open(c).ok();
    if let Some(store) = &local {
        store.enable_analytics()?;
    }
    let base = format!("http://{}:{}/api/v1", c.server.host, c.server.port);
    let client = ureq::Agent::new_with_defaults();
    if local.is_none() {
        let health: Value = client
            .get(format!(
                "http://{}:{}/health/ready",
                c.server.host, c.server.port
            ))
            .config()
            .timeout_global(Some(std::time::Duration::from_secs(5)))
            .build()
            .call()?
            .body_mut()
            .read_json()?;
        anyhow::ensure!(
            health["storage_identity"].as_str() == Some(c.storage_identity()?.as_str()),
            "MCP proxy refused: running service does not own the configured analytics database"
        );
    }
    serve(
        |route, args| call_budget(local.as_ref(), &client, &base, route, args),
        |op, filter| {
            if let Some(store) = &local {
                Ok(analytics::query(store, op, filter)?.to_string())
            } else {
                query_remote(&client, &base, op, filter)
            }
        },
        || {
            if local.is_none() {
                // These protocol requests have no analytics or budget HTTP call of their own.
                let _ = client
                    .post(format!("{base}/mcp/activity"))
                    .config()
                    .timeout_global(Some(std::time::Duration::from_secs(2)))
                    .build()
                    .send_empty();
            }
        },
    )
}
fn serve(
    budget: impl Fn(&str, &Value) -> Value,
    query: impl Fn(&str, &Filter) -> Result<String>,
    activity: impl Fn(),
) -> Result<()> {
    use std::io::{BufRead, Write};
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        anyhow::ensure!(line.len() <= 1024 * 1024, "MCP input exceeds 1 MiB");
        let r: Value = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(_) => continue,
        };
        if r.get("id").is_none() {
            continue;
        }
        if matches!(
            r["method"].as_str(),
            Some(
                "initialize"
                    | "ping"
                    | "tools/list"
                    | "resources/list"
                    | "resources/templates/list"
                    | "prompts/list"
                    | "prompts/get"
            )
        ) {
            activity();
        }
        println!("{}", envelope(&r["id"], dispatch(&r, &budget, &query)));
        std::io::stdout().flush()?;
    }
    Ok(())
}
fn envelope(id: &Value, result: Result<Value>) -> Value {
    match result {
        Ok(v) => json!({"jsonrpc":"2.0","id":id,"result":v}),
        Err(_) => {
            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"Invalid request. See the tool schema for valid arguments."}})
        }
    }
}
/// One message from a connected computer, answered through this service's own API. None for a message without an id.
pub fn answer(base: &str, request: &Value) -> Option<Value> {
    let client = ureq::Agent::new_with_defaults();
    let result = dispatch(
        request,
        &|route, args| call_budget(None, &client, base, route, args),
        &|op, filter| query_remote(&client, base, op, filter),
    );
    Some(envelope(request.get("id")?, result))
}
fn dispatch(
    r: &Value,
    budget: &impl Fn(&str, &Value) -> Value,
    query: &impl Fn(&str, &Filter) -> Result<String>,
) -> Result<Value> {
    let p = &r["params"];
    Ok(match r["method"].as_str().unwrap_or("") {
        "initialize" => {
            json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{},"resources":{},"prompts":{}},"serverInfo":{"name":"t3-usage-intelligence","version":"0.1.0"},"instructions":"Redacted analytics and spend reservations. Null means unavailable. Only proceed with a spend when allowed is true."})
        }
        "ping" => json!({}),
        "tools/list" => {
            let mut tools: Vec<_> = TOOLS.iter().map(|(n,op)| {
                let mut input = schema();
                if !analytics::supports_cursor(op) {
                    input["properties"].as_object_mut().unwrap().remove("cursor");
                }
                let description = if *n == "thread_cost" {
                    input["required"] = json!(["id"]);
                    "Estimated model token costs for a thread, with model turns, tools and run retries. Supply the thread id."
                } else {
                    "Read-only redacted T3 usage. Missing telemetry is null. Up to 500 rows."
                };
                json!({"name":n,"description":description,"inputSchema":input})
            }).collect();
            tools.extend(BUDGET_TOOLS.iter().map(|(name, _, description)| json!({"name":name,"description":description,"inputSchema":budget_schema(name)})));
            json!({"tools":tools})
        }
        "tools/call" => {
            if let Some((_, route, _)) = BUDGET_TOOLS
                .iter()
                .find(|(name, _, _)| Some(*name) == p["name"].as_str())
            {
                return Ok(budget(route, &p["arguments"]));
            }
            let op = TOOLS
                .iter()
                .find(|(n, _)| Some(*n) == p["name"].as_str())
                .ok_or_else(|| anyhow::anyhow!("Unknown tool"))?
                .1;
            let f: Filter =
                serde_json::from_value(p.get("arguments").cloned().unwrap_or(json!({})))?;
            json!({"content":[{"type":"text","text":query(op,&f)?}],"isError":false})
        }
        "resources/list" => {
            json!({"resources":(["overview","projects","quota/current","quota/resets","data-quality"].iter().map(|x|json!({"uri":format!("t3analytics://{x}"),"name":x,"mimeType":"application/json"})).collect::<Vec<_>>())})
        }
        "resources/templates/list" => {
            json!({"resourceTemplates":(["projects/{project_id}","threads/{thread_id}","agents/{agent_run_id}"].iter().map(|x|json!({"uriTemplate":format!("t3analytics://{x}"),"name":x,"mimeType":"application/json"})).collect::<Vec<_>>())})
        }
        "resources/read" => {
            let uri = p["uri"].as_str().unwrap_or("");
            let path = uri
                .strip_prefix("t3analytics://")
                .ok_or_else(|| anyhow::anyhow!("Invalid URI"))?;
            let mut f = Filter::default();
            let (op, id) = path.split_once('/').unwrap_or((path, ""));
            let route = if ["projects", "threads", "agents"].contains(&op) && !id.is_empty() {
                f.id = Some(id.into());
                op
            } else {
                path
            };
            json!({"contents":[{"uri":uri,"mimeType":"application/json","text":query(route,&f)?}]})
        }
        "prompts/list" => {
            json!({"prompts":PROMPTS.iter().map(|n|json!({"name":n,"description":"Analyse observed usage with explicit telemetry gaps"})).collect::<Vec<_>>()})
        }
        "prompts/get" => {
            let name = p["name"].as_str().unwrap_or("");
            anyhow::ensure!(PROMPTS.contains(&name), "Unknown prompt");
            json!({"messages":[{"role":"user","content":{"type":"text","text":format!("Perform {name} using analytics tools. State range/timezone. Treat null as unknown. Distinguish complete quota windows. Behavioural proxies are not quality measurements.")}}]})
        }
        _ => anyhow::bail!("Unsupported method"),
    })
}
fn call_budget(
    s: Option<&Store>,
    client: &ureq::Agent,
    base: &str,
    route: &str,
    args: &Value,
) -> Value {
    let response = if s.is_some() {
        None
    } else {
        (|| {
            let mut response = client
                .post(format!("{base}/budget/{route}"))
                .config()
                .timeout_global(Some(std::time::Duration::from_secs(5)))
                .http_status_as_error(false)
                .build()
                .send_json(args)?;
            let failed = !response.status().is_success();
            Ok::<_, ureq::Error>((failed, response.body_mut().read_json::<Value>()?))
        })()
        .ok()
    };
    let (failed, value) = response.unwrap_or_else(|| (true, json!({
        "allowed":false,"reason":"The configured Runtrace service is unavailable. Start it to manage spend reservations."
    })));
    json!({"content":[{"type":"text","text":value.to_string()}],"isError":failed})
}
fn query_remote(client: &ureq::Agent, base: &str, op: &str, f: &Filter) -> Result<String> {
    f.validate()?;
    let mut request = client.get(format!("{base}/{op}"));
    let value = serde_json::to_value(f)?;
    for (k, v) in value.as_object().unwrap() {
        if !v.is_null() {
            let text = v.as_str().map(str::to_string).unwrap_or(v.to_string());
            request = request.query(k, &text);
        }
    }
    Ok(request.call()?.body_mut().read_to_string()?)
}

#[cfg(test)]
mod tests {
    #[test]
    fn strict_schema() {
        assert_eq!(super::schema()["additionalProperties"], false);
        assert_eq!(super::TOOLS.len(), 23);
        let listed = super::dispatch(
            &super::json!({"method":"tools/list"}),
            &|_, _| unreachable!(),
            &|_, _| unreachable!(),
        )
        .unwrap();
        let thread_cost = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "thread_cost")
            .unwrap();
        assert_eq!(thread_cost["inputSchema"]["required"], super::json!(["id"]));
    }
}
