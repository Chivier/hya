//! Tool identity, input forms and their schema are independent of the JavaScript runtime.
use hya_domain::domain::{ToolName, ToolSchema, tool_error::ToolError};
use serde_json::{Value, json};

/// The tool when its variables last for the session.
pub const REPL_TOOL_NAME: &str = "repl-mode__run";
/// The tool when every script starts empty. A registry holds this tool or the REPL, never both.
pub const TOOL_NAME: &str = "code-mode__run";
const NAME_PAT: &str = "^[a-z0-9][a-z0-9-]{0,63}$";
const FORMS: &str = "{script: string, args?: object, save_as?: string}, {run: string, args?: object}, {list: true}, {show: string}, or {reset: true}";

pub(super) enum Input {
    Inline(String, Value, Option<String>),
    Run(String, Value),
    List,
    Show(String),
    Reset,
}

/// The name of the tool with (`repl`) or without variables that last.
pub fn tool_name(repl: bool) -> &'static str {
    if repl { REPL_TOOL_NAME } else { TOOL_NAME }
}

pub(super) fn schema(repl: bool) -> ToolSchema {
    let name = json!({"type": "string", "pattern": NAME_PAT});
    ToolSchema {
        name: ToolName::new(tool_name(repl)),
        description: DESCRIPTION
            .replace("{intro}", if repl { REPL_INTRO } else { ONE_SHOT_INTRO })
            .replace("{lifetime}", if repl { REPL } else { ONE_SHOT }),
        output_schema: None,
        input_schema: json!({"type": "object", "oneOf": [
            {"type": "object", "properties": {"script": {"type":"string"}, "args": {"type":"object"}, "save_as": name}, "required": ["script"], "additionalProperties": false},
            {"type": "object", "properties": {"run": name, "args": {"type":"object"}}, "required": ["run"], "additionalProperties": false},
            {"type": "object", "properties": {"list": {"const": true}}, "required": ["list"], "additionalProperties": false},
            {"type": "object", "properties": {"show": name}, "required": ["show"], "additionalProperties": false},
            {"type": "object", "properties": {"reset": {"const": true}}, "required": ["reset"], "additionalProperties": false},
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
    if obj.len() == 1 && v["reset"] == true {
        return Ok(Input::Reset);
    }
    Err(bad())
}

const REPL_INTRO: &str =
    "Run a TypeScript program in your REPL. The program calls your other tools.";
const ONE_SHOT_INTRO: &str = "Run a TypeScript program that calls your other tools.";
const REPL: &str = "The REPL is your own workspace for this session, and you decide what it holds. Top-level variables, functions and classes are stored in it and stay available to your later scripts, also after a script fails or times out. Reuse them: load data into a variable once, compute on it in the script and print only the part you need; the next script continues with the variable instead of fetching or parsing the data again. Keep functions that you need more than once there too. A program you start with `bash`, such as `python3 -c`, forgets its data when it ends, so use it only for what a script cannot do. You can declare a name again. Names of the globals below and of JavaScript built-ins last for one script. A result that says `REPL: started empty` or `REPL: cleared` means that earlier variables are gone.";
const ONE_SHOT: &str = "Every script starts empty: variables do not reach later scripts.";

const DESCRIPTION: &str = r#"{intro} Only what the program outputs comes back to you, so one script can search for tools, call several tools, run them in parallel, branch on their results, and filter or combine them.

Input is one of: `{script, args?, save_as?}` runs a program (`save_as` stores it under a name, also when it fails); `{run, args?}` runs a stored program with new `args`; `{list: true}` lists stored programs; `{show: name}` returns a stored program's source and last error so you can repair it; `{reset: true}` clears the session's variables.

{lifetime}

`script` is TypeScript, the body of an async function: top-level `await` and `return` work. Types are erased before it runs and are not checked; `enum`, `namespace`, decorators, and class modifiers such as `private` are refused. It has no file, network, import, or timer access. Start by searching for the tool you need with `tools.search(query, {limit?, namespace?})` (also `searchTools`), which returns `[{name, description}]`. Call a result with `await tools.call(name, args)`. `tools.call_async(name, args)` starts a call and returns a handle immediately; `await tools.get_result(handle)` waits for that call, so you can start several calls before collecting their results. A call still running when the script returns is stopped: collect every handle, and use `bash` with `background: true` for work that should outlive the script. File and shell tools resolve to `{title, output, metadata}`, where `output` is the text you would see when calling the tool directly, cut when it is long. `bash` adds `text`: everything the command printed, up to 16 MiB, without the status line, so `JSON.parse((await tools.bash({command: "cat data.json"})).text)` works. An image that `read` returns is attached to the result of the script, so you see it in the next step. A failed or denied call rejects with an `Error` with the error text in `message` and the structured diagnostic in `error` (tool, type, code, message, and optional hint, retryable and details); use `Promise.allSettled` to keep the results of calls that succeed.

The script also has these globals:

- `args`: the `args` object of the call, or `{}`.
- `describeTool(name)` returns `{name, description, declaration}`, where `declaration` types the call's arguments and, when the tool declares it, its result, or `undefined`. Execute it through `tools.call`, even when the declaration shows a method-shaped signature. `describeNamespace(name)` returns namespace metadata and its tools, or `undefined`.
- `await models.classify({state, questions})` asks the configured judge model typed questions (`bool`, `choice`, `score`) about `state`; it rejects when no judge is configured.
- `text(value)` adds an item to the output (a string as is, anything else as JSON); `return value` does the same. `console.log(...)` adds a line to a separate console block.
- `await artifact(text, mediaType?)` stores text in the host-managed artifact store and returns `{uri, media_type, bytes}`. It does not grant the script filesystem access.
- An optional first line sets limits: `// @options: {"timeout_ms": 1800000, "max_output_chars": 8000, "max_concurrency": 32}` (each limit has a host-enforced upper bound). Calls beyond `max_concurrency` wait for a free slot.

Output longer than `max_output_chars` keeps only its start and end, and the result names an `artifact://` URI with the whole text that `read` accepts. Select what you need inside the program instead: slice file text, filter matches, summarise command output. The result ends with one trace line per tool, agent, or judge call (source line, call, arguments, outcome, time). Calls are real: calls made before an error are not undone. Before anything runs, the program is checked for syntax errors, unknown tools, missing required arguments, and unavailable globals; a program that fails the check makes no call, and the result names the line and column to fix."#;
