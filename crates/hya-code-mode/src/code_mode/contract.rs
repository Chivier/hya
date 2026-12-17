//! Tool identity, input forms and their schema are independent of the JavaScript runtime.
use hya_domain::domain::{ToolName, ToolSchema, tool_error::ToolError};
use serde_json::{Value, json};

pub const TOOL_NAME: &str = "code-mode__run";
const NAME_PAT: &str = "^[a-z0-9][a-z0-9-]{0,63}$";
const FORMS: &str = "{script: string, args?: object, save_as?: string}, {run: string, args?: object}, {list: true}, or {show: string}";

pub(super) enum Input {
    Inline(String, Value, Option<String>),
    Run(String, Value),
    List,
    Show(String),
}

pub(super) fn schema(agent_run: bool) -> ToolSchema {
    let name = json!({"type": "string", "pattern": NAME_PAT});
    ToolSchema {
        name: ToolName::new(TOOL_NAME),
        description: description(agent_run),
        output_schema: None,
        input_schema: json!({"type": "object", "oneOf": [
            {"type": "object", "properties": {"script": {"type":"string"}, "args": {"type":"object"}, "save_as": name}, "required": ["script"], "additionalProperties": false},
            {"type": "object", "properties": {"run": name, "args": {"type":"object"}}, "required": ["run"], "additionalProperties": false},
            {"type": "object", "properties": {"list": {"const": true}}, "required": ["list"], "additionalProperties": false},
            {"type": "object", "properties": {"show": name}, "required": ["show"], "additionalProperties": false},
        ]}),
    }
}

pub(super) fn parse_input(v: &Value) -> Result<Input, ToolError> {
    let bad = || ToolError::Input(format!("run input must be exactly one of {FORMS}"));
    let obj = v.as_object().ok_or_else(bad)?;
    let ok_ks = |ks: &[&str]| obj.keys().all(|k| ks.contains(&k.as_str()));
    let args = match obj.get("args") {
        Some(a) if a.is_object() => a.clone(),
        Some(_) => return Err(bad()),
        None => json!({}),
    };
    let ok_ch = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let name = |k: &str| -> Result<Option<String>, ToolError> {
        let Some(x) = obj.get(k) else { return Ok(None) };
        let ok = |s: &&str| {
            s.len() <= 64
                && s.bytes().next().is_some_and(ok_ch)
                && s.bytes().all(|b| ok_ch(b) || b == b'-')
        };
        x.as_str()
            .filter(ok)
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| ToolError::Input(format!("{k} must match {NAME_PAT}; forms: {FORMS}")))
    };
    if let Some(s) = v["script"].as_str()
        && ok_ks(&["script", "args", "save_as"])
    {
        return Ok(Input::Inline(s.into(), args, name("save_as")?));
    }
    if obj.len() == 1 && v["list"] == true {
        return Ok(Input::List);
    }
    if v["run"].is_string()
        && ok_ks(&["run", "args"])
        && let Some(n) = name("run")?
    {
        return Ok(Input::Run(n, args));
    }
    if v["show"].is_string()
        && obj.len() == 1
        && let Some(n) = name("show")?
    {
        return Ok(Input::Show(n));
    }
    Err(bad())
}

fn description(agent_run: bool) -> String {
    let (a1, a2, a3) = if agent_run {
        (
            " and can run child agents",
            "- `await agent({agent, prompt, description?, result?, model?, effort?, timeout_secs?})` (or `agents.run(...)`) starts one child agent you may run and waits for its report; it resolves to `{handle, session, status, report, result}`. `result` maps field names to descriptions: the child must end its report with a `RESULT: {...}` line holding those fields, which comes back parsed as `result` (or `null`). A child gets 600 seconds unless you pass `timeout_secs` (at most 1800). Start several with `Promise.all`.\n",
            "tool, agent, or judge call",
        )
    } else {
        ("", "", "tool or judge call")
    };
    format!(
        "Run a TypeScript program that calls your other tools{a1}. Only what the program outputs comes back to you, so one call can run several tools, run them in parallel, branch on their results, and filter or combine them before you read them.\n\nInput is one of: `{{script, args?, save_as?}}` runs a program (`save_as` stores it under a name, also when it fails); `{{run, args?}}` runs a stored program with new `args`; `{{list: true}}` lists stored programs; `{{show: name}}` returns a stored program's source and last error so you can repair it.\n\n`script` is TypeScript, the body of an async function: top-level `await` and `return` work. Types are erased before it runs and are not checked; `enum`, `namespace`, decorators, and class modifiers such as `private` are refused. It has no file, network, import, or timer access; it reaches the outside only through these globals:\n\n- `args`: the `args` object of the call, or `{{}}`.\n- `await tools.<name>(args)` calls a tool with the arguments you would pass it directly and resolves to the tool's result value. A character of the tool name that cannot be part of a JavaScript identifier becomes `_`. File and shell tools resolve to an object such as `{{title, output, metadata}}` whose `output` is the text you would see when calling the tool directly. A failed or denied call rejects with an `Error` with the error text in `message` and the structured diagnostic in `error` (tool, type, code, message, and optional hint, retryable and details); use `Promise.allSettled` to keep the results of the calls that succeed.\n- `ALL_TOOLS` is `[{{name, description}}]` for every tool the program can call. `searchTools(query, {{limit?, namespace?}})` returns the tools that fit a task as `[{{name, description}}]` with each description's first paragraph: tools named exactly in `query` first, then by relevance, 8 unless `limit` says otherwise; `namespace` keeps one MCP server's tools (`mcp__github` or `github`). `describeTool(name)` returns `{{name, description, declaration}}`, where `declaration` types the call as TypeScript, or `undefined`. `describeNamespace(name)` returns `{{name, description?, instructions?, tools}}` for the tools sharing a name prefix such as an MCP server's, with what the server says about using them, or `undefined`.\n{a2}- `await models.classify({{state, questions}})` asks the configured judge model typed questions (`bool`, `choice`, `score`) about `state`; it rejects when no judge is configured.\n- `text(value)` adds an item to the output (a string as is, anything else as JSON); `return value` does the same. `console.log(...)` adds a line to a separate console block.\n- An optional first line sets limits: `// @options: {{\"timeout_ms\": 1800000, \"max_output_chars\": 3000}}` (at most 3000000 and 3600).\n\nOutput longer than `max_output_chars` keeps only its start and end, so select what you need inside the program: slice file text, filter matches, summarise command output. The result ends with one trace line per {a3} (source line, call, arguments, outcome, time). Calls are real: calls made before an error are not undone. Before anything runs, the program is checked for syntax errors, unknown tools, missing required arguments, and unavailable globals; a program that fails the check makes no call, and the result names the line and column to fix."
    )
}
