"""Seeded dashboard queries and arguments for the tools advertised over MCP."""

import datetime as dt
import random

from common import INSTANCE, iso


# dashboard/src/lib/data.ts, lib/storyHooks.ts, pages, and components/UpdateNotice.tsx.
DASHBOARD = (
    "overview", "activity/hourly", "models", "usage/projects", "usage/machines",
    "usage/tools", "usage/tool-summary", "usage/tool-hours", "usage/efficiency",
    "projects", "threads", "agents", "model-turns", "tool-calls", "timeline", "search",
    "data-quality", "data-quality/fields", "storage", "quota/current", "quota/live",
    "quota/windows", "quota/resets", "quota/samples", "quota/notifications", "update",
)
USAGE_AGGREGATES = ("usage/harnesses", "usage/threads", "usage/series")

TIME_ROUTES = {
    "overview", "activity/hourly", "models", "usage/projects", "usage/machines", "usage/tools",
    "usage/tool-summary", "usage/tool-hours", "usage/efficiency", "model-turns", "tool-calls",
    "search", "quota/samples",
}
PROJECT_ROUTES = TIME_ROUTES - {"usage/projects", "quota/samples"} | {"threads", "agents"}
MODEL_ROUTES = PROJECT_ROUTES - {"models", "usage/machines", "threads", "agents"}
HARNESS_ROUTES = {"overview", "activity/hourly", "usage/tools", "usage/tool-summary", "usage/efficiency"}
TOOLS = {
    "analytics_overview": "overview", "usage_by_hour": "activity/hourly", "usage_by_model": "models",
    "usage_by_project": "usage/projects", "usage_by_machine": "usage/machines", "quota_current": "quota/current",
    "quota_live": "quota/live", "quota_history": "quota/windows", "quota_waste": "quota/resets",
    "list_projects": "projects", "get_project": "projects", "list_threads": "threads", "get_thread": "threads",
    "get_thread_timeline": "timeline", "get_agent_tree": "agents", "list_tool_calls": "tool-calls",
    "list_model_turns": "model-turns", "thread_cost": "cost/thread",
    "search_conversations": "search", "compare_models": "models", "compare_projects": "usage/projects",
    "data_quality_report": "data-quality", "storage_statistics": "storage",
}
BUDGET_PROVIDER = "runtrace-benchmark"
BUDGET_ESTIMATE = {"quota_pct": 0.01}
MODELS = ("gpt-5.4", "claude-sonnet-4-6", "grok-4", "gpt-5.3-codex")
PROVIDERS = ("openai", "anthropic", "xai", "openai")
HARNESSES = ("codex", "claudeAgent", "grok", "codex")
TERMS = ("parser", "migration", "build", "routing", "storage", "dashboard", "review")


def filters(route, phase, rng, fixture, mcp=False):
    as_of = dt.datetime.fromisoformat(fixture["as_of"])
    project = f"project-{rng.randrange(min(20, fixture['projects']))}"
    model = rng.randrange(len(MODELS))
    thread = f"thread-{rng.randrange(fixture['threads'])}"
    tool = f"{thread}-run-{rng.randrange(4)}-tool-{rng.randrange(4)}"
    variant = phase % 10
    query = {}
    if route in TIME_ROUTES:
        if variant == 1 and route != "quota/samples":
            pass  # All-time totals and search.
        elif variant == 2:
            query.update(since=iso(as_of - dt.timedelta(days=60)), until=iso(as_of - dt.timedelta(days=30)))
        else:
            days = 15 if route == "model-turns" else 7
            query["since"] = iso(as_of - dt.timedelta(days=days))
    if route in PROJECT_ROUTES and variant in (3, 4):
        query["project"] = project
    if route in MODEL_ROUTES and variant in (4, 5):
        query["model"] = MODELS[model]
    if route in HARNESS_ROUTES and variant == 6:
        query.update(provider=PROVIDERS[model], harness=HARNESSES[model])
    if variant == 7 and route != "update":
        query["instance"] = INSTANCE
    if variant == 8 and not mcp and route in {"overview", "threads", "data-quality", "usage/tools"}:
        query["run_status"] = "completed"

    offset = (0, 0, 100, 0, 0, 500, 0, 100, 0, 1000)[variant]
    if route in {"threads", "agents", "model-turns", "tool-calls"}:
        page = 100 if mcp else (1000 if route == "tool-calls" else 5000)
        query.update(limit=page, offset=offset, include_content=False)
        if route == "model-turns" and not mcp:
            query["shape"] = "lean"
        if not mcp and variant == 9 and route in {"agents", "tool-calls"}:
            query = {"id": tool if route == "tool-calls" else f"{thread}-run-2-agent",
                     "limit": 1, "include_content": True}
    if route == "projects":
        query["limit"] = 100 if mcp else 500
    if route == "timeline":
        query.update(id=thread, include_content=variant % 2 == 0, limit=100, offset=0)
    if route == "search":
        query.update(q=rng.choice(TERMS), include_content=variant % 5 != 0, limit=25, offset=offset % 150)
    if not mcp and route == "search" and variant in (0, 1, 7, 9):
        query.pop("since", None)  # Search has no default range in the dashboard.
    return query


def tool_args(tool, phase, rng, fixture):
    name = tool["name"]
    if name == "can_i_spend":
        return {"provider": BUDGET_PROVIDER, "estimate": BUDGET_ESTIMATE}, True
    if name == "report_spend":
        return {"actual": BUDGET_ESTIMATE}, True
    if name == "release_spend":
        return {}, True
    schema = tool.get("inputSchema", {})
    known = name in TOOLS
    route = TOOLS.get(name, "overview")
    query = filters(route, phase, rng, fixture, mcp=True)
    if name in {"get_thread", "get_agent_tree", "get_project"}:
        thread = rng.randrange(fixture["threads"])
        source = {"get_thread": f"thread-{thread}", "get_agent_tree": f"thread-{thread}",
                  "get_project": f"project-{rng.randrange(fixture['projects'])}"}[name]
        query = {"id": source, "limit": 100 if name == "get_agent_tree" else 1,
                 "include_content": phase % 2 == 0}
    if name == "thread_cost":
        query = {"id": f"thread-{rng.randrange(fixture['threads'])}", "limit": 100}
    props = schema.get("properties", {})
    query = {key: value for key, value in query.items() if key in props}
    for key in schema.get("required", []):
        if key in query:
            continue
        prop = props.get(key, {})
        suggestions = {"project": "project-0", "id": "thread-0", "q": "parser", "limit": 100,
                       "instance": INSTANCE, "since": fixture["as_of"], "model": MODELS[0]}
        default = {"string": "synthetic", "boolean": False, "object": {}, "array": [],
                   "number": prop.get("minimum", 1), "integer": prop.get("minimum", 1)}
        query[key] = prop.get("default", prop.get("enum", [suggestions.get(key, default.get(prop.get("type")))])[0])
    return query, known


def plan(fixture, tools, phases, seed, usage_aggregates=False):
    rng = random.Random(seed)
    routes = DASHBOARD + (USAGE_AGGREGATES if usage_aggregates else ())
    for phase in range(phases):
        dashboard = [{"metric": "M2", "operation": op, "arguments": filters(op, phase, rng, fixture)}
                     for op in DASHBOARD]
        if usage_aggregates:
            as_of = dt.datetime.fromisoformat(fixture["as_of"])
            for operation in USAGE_AGGREGATES:
                arguments = {}
                if phase % 3 == 0:
                    arguments["since"] = iso(as_of - dt.timedelta(days=7))
                if phase % 3 == 2:
                    arguments.update(
                        since=iso(as_of - dt.timedelta(days=60)), until=iso(as_of - dt.timedelta(days=30)),
                        instance=INSTANCE, model=MODELS[0], run_status="completed", project="project-0",
                    )
                if operation == "usage/series" and phase % 3 == 1:
                    arguments["bucket_minutes"] = 10080
                dashboard.append({"metric": "M2", "operation": operation, "arguments": arguments})
        mcp = []
        for tool in tools:
            arguments, known = tool_args(tool, phase, rng, fixture)
            mcp.append({"metric": "M3", "operation": tool["name"], "arguments": arguments,
                        "argument_source": "curated" if known else "schema"})
        rng.shuffle(dashboard)
        rng.shuffle(mcp)
        for sample, item in enumerate(dashboard + mcp):
            item.update(sample_id=phase * (len(routes) + len(tools)) + sample, phase=phase + 1)
        yield dashboard, mcp
