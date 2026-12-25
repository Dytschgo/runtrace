use anyhow::Result;
use serde_json::{Value, json};
use t3ui_core::{
    analytics::{self, Filter},
    mcp_protocol::{self, BUDGET_TOOLS, TOOLS},
    storage::Store,
};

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
        if r["method"]
            .as_str()
            .is_some_and(mcp_protocol::is_local_method)
        {
            activity();
        }
        println!(
            "{}",
            mcp_protocol::envelope(&r["id"], dispatch(&r, &budget, &query))
        );
        std::io::stdout().flush()?;
    }
    Ok(())
}

/// One message from a connected computer, answered through this service's own API. None for a message without an id.
pub fn answer(client: &ureq::Agent, base: &str, request: &Value) -> Option<Value> {
    let result = dispatch(
        request,
        &|route, args| call_budget(None, client, base, route, args),
        &|op, filter| query_remote(client, base, op, filter),
    );
    Some(mcp_protocol::envelope(request.get("id")?, result))
}
fn dispatch(
    r: &Value,
    budget: &impl Fn(&str, &Value) -> Value,
    query: &impl Fn(&str, &Filter) -> Result<String>,
) -> Result<Value> {
    if let Some(local) = mcp_protocol::local_reply(r) {
        return local;
    }
    let p = &r["params"];
    Ok(match r["method"].as_str().unwrap_or("") {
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
        assert_eq!(
            t3ui_core::mcp_protocol::schema()["additionalProperties"],
            false
        );
        assert_eq!(t3ui_core::mcp_protocol::TOOLS.len(), 23);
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
