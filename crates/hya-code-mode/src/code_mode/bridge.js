// Installed once per VM. Scripts can change any built-in, so the ones used here are kept.
(enqueue, emit) => {
  const { parse, stringify } = JSON;
  const ScriptError = Error;
  const HostPromise = Promise;
  const HostMap = Map;
  const HostSet = Set;
  const { create, defineProperty, freeze, keys, values: valuesOf } = Object;
  const { isArray } = Array;
  const { isInteger } = Number;
  const { log, max } = Math;
  const host = globalThis;
  // The script that is running, or 0 after its end.
  let call = 0;
  let agentRun = false;
  let allTools = [];
  let schemas = [];
  let names = [];
  let namespaces = [];
  let docs = [];
  let freq = new HostMap();
  let avg = 0;
  let canonical = new HostMap();
  let catalog = new HostMap();
  const pending = new HostMap();
  const asyncCalls = new HostMap();
  const insert = pending.set.bind(pending);
  const remove = pending.delete.bind(pending);
  const get = pending.get.bind(pending);
  const frames = /code-mode-script-(\d+)\.js:(\d+)/g;
  // The line of the running script, or 0 when only code from an earlier one is on the stack.
  const locate = (stack) => {
    let found = false;
    frames.lastIndex = 0;
    for (let m; (m = frames.exec(stack)); ) {
      if (+m[1] === call) return +m[2];
      found = true;
    }
    return found ? 0 : undefined;
  };

  const norm = (s) => s.trim().toLowerCase().replace(/-/g, "_");
  const tokens = (s) => {
    const out = [];
    for (const part of s.split(/[^a-zA-Z0-9]+/)) {
      if (!part) continue;
      for (const seg of part.replace(/([a-z0-9])([A-Z])/g, "$1 $2").split(" ")) {
        if (seg) out.push(seg.toLowerCase());
      }
    }
    return out;
  };
  const argText = (v, out) => {
    if (isArray(v)) { v.forEach((x) => argText(x, out)); return; }
    if (!v || typeof v !== "object") return;
    if (v.properties && typeof v.properties === "object") out.push(...keys(v.properties));
    if (typeof v.description === "string") out.push(v.description);
    if (isArray(v.enum)) out.push(...v.enum.filter((x) => typeof x === "string"));
    valuesOf(v).forEach((x) => argText(x, out));
  };
  const summary = (d) => {
    const first = d.trim().split("\n\n")[0].replace(/\s+/g, " ");
    return first.length > 300 ? first.slice(0, 300) + "…" : first;
  };
  const index = () => {
    freq = new HostMap();
    docs = schemas.map((s, i) => {
      const parts = [s.name, s.description];
      argText(s.input_schema, parts);
      const terms = new HostMap();
      let len = 0;
      for (const t of parts.flatMap(tokens)) { terms.set(t, (terms.get(t) ?? 0) + 1); len++; }
      for (const t of terms.keys()) freq.set(t, (freq.get(t) ?? 0) + 1);
      const nsIdx = s.name.lastIndexOf("__");
      const ns = nsIdx >= 0 ? norm(s.name.slice(0, nsIdx)) : null;
      const loc = norm(nsIdx >= 0 ? s.name.slice(nsIdx + 2) : s.name);
      const exact = [norm(s.name), norm(names[i])];
      if (loc.includes("_")) exact.push(loc);
      return { terms, len, exact, ns, hit: { name: s.name, description: summary(s.description) } };
    });
    avg = docs.reduce((a, d) => a + d.len, 0) / max(docs.length, 1);
  };
  const inNs = (d, w) => d.ns !== null && (d.ns === w || (d.ns.startsWith("mcp__") && d.ns.slice(5) === w));

  const display = (value) =>
    typeof value === "string" ? value : stringify(value) ?? "undefined";
  const schedule = (kind, name, input) => {
    // Queued arguments and results live outside the sandbox memory limit.
    if (pending.size >= 10000) throw new ScriptError("too many unfinished calls (10000); is an `await` missing?");
    if (!call) throw new ScriptError("the script that made this call has ended");
    // After an `await`, code from an earlier script has no caller on the stack.
    const line = locate(new ScriptError().stack) ?? 0;
    const raw = stringify(input);
    if (raw === undefined) parse("undefined");
    const seq = enqueue(kind, name, line, raw);
    const promise = new HostPromise((resolve, reject) => insert(seq, [resolve, reject, line]));
    return { seq, promise };
  };
  const invoke = (kind, name) => (input) => schedule(kind, name, input).promise;
  const resolve = (method, name) => {
    const tool = canonical.get(name);
    if (tool === undefined) throw new TypeError(`tools.${method}: unknown tool \`${String(name)}\``);
    return tool;
  };
  // Not async: a full queue must stop a loop that never awaits. An unknown name still rejects.
  const callTool = (name, input) => canonical.has(name)
    ? schedule("tool", canonical.get(name), input).promise
    : (async () => resolve("call", name))();
  const callAsync = (name, input) => {
    const { seq, promise } = schedule("tool", resolve("call_async", name), input);
    const handle = `code-mode-call:${call}:${seq}`;
    asyncCalls.set(handle, promise);
    return handle;
  };
  const getResult = async (handle) => {
    if (!asyncCalls.has(handle)) {
      throw new TypeError("tools.get_result needs a handle that tools.call_async returned in this script; a call is stopped when its script ends");
    }
    return asyncCalls.get(handle);
  };
  const artifact = (body, mediaType = "text/plain") => {
    if (typeof body !== "string") throw new TypeError("artifact body must be a string");
    if (typeof mediaType !== "string" || mediaType.trim() === "") {
      throw new TypeError("artifact media type must be a non-empty string");
    }
    return schedule("artifact", "artifact", {body, media_type: mediaType}).promise;
  };
  const describeTool = (name) => catalog.get(name);
  const searchTools = (query, options) => {
    const { limit = 8, namespace } = options ?? {};
    if (typeof query !== "string" || query.trim() === "") throw new TypeError("searchTools needs a non-empty query string");
    if (!isInteger(limit) || limit <= 0) throw new TypeError("searchTools limit must be a positive integer");
    if (namespace !== undefined && typeof namespace !== "string") throw new TypeError("searchTools namespace must be a string");
    const want = namespace !== undefined ? norm(namespace) : null;
    const ok = (i) => want === null || inNs(docs[i], want);
    const ranked = [];
    for (const w of query.split(/[\s,]+/).map(norm)) {
      for (let i = 0; i < docs.length; i++) if (ok(i) && docs[i].exact.includes(w) && !ranked.includes(i)) ranked.push(i);
    }
    const qTerms = [...new HostSet(tokens(query))];
    const scored = [];
    for (let i = 0; i < docs.length; i++) {
      if (!ok(i) || ranked.includes(i)) continue;
      let sc = 0;
      for (const t of qTerms) {
        const tf = docs[i].terms.get(t);
        if (!tf) continue;
        const df = freq.get(t);
        const idf = log(1 + (docs.length - df + 0.5) / (df + 0.5));
        sc += (idf * tf * 2.2) / (tf + 1.2 * (0.25 + (0.75 * docs[i].len) / avg));
      }
      if (sc > 0) scored.push([i, sc]);
    }
    scored.sort((a, b) => b[1] - a[1] || a[0] - b[0]);
    for (const [i] of scored) ranked.push(i);
    return ranked.slice(0, limit).map((i) => docs[i].hit);
  };
  const describeNamespace = (name) => {
    if (typeof name !== "string") throw new TypeError("describeNamespace needs a namespace name string");
    const want = norm(name);
    const ms = docs.map((_, i) => i).filter((i) => inNs(docs[i], want));
    if (ms.length === 0) return undefined;
    const toolName = schemas[ms[0]].name;
    const prefix = toolName.slice(0, toolName.lastIndexOf("__"));
    const meta = namespaces.find((n) => n.name === prefix);
    return { ...(meta ?? { name: prefix }), tools: ms.map((i) => docs[i].hit) };
  };
  const tools = create(null);
  const fix = (name, value) => defineProperty(host, name, { value, enumerable: true });
  const set = (name, value) => defineProperty(host, name, { value, writable: true, enumerable: true, configurable: true });
  fix("tools", tools);
  fix("describeTool", describeTool);
  fix("searchTools", searchTools);
  fix("describeNamespace", describeNamespace);
  fix("artifact", artifact);
  fix("models", freeze({ classify: invoke("classify", "models.classify") }));
  fix("text", (value) => emit(false, display(value)));
  fix("console", freeze({ log: (...values) => emit(true, values.map(display).join(" ")) }));
  defineProperty(host, "ALL_TOOLS", { get: () => allTools, enumerable: true });
  const run = invoke("agent", "agents.run");
  const agents = freeze({ run });

  const load = (nextSchemas, nextNames, nextNamespaces, nextAgentRun) => {
    [schemas, names, namespaces, agentRun] = [nextSchemas, nextNames, nextNamespaces, nextAgentRun];
    index();
    canonical = new HostMap(schemas.flatMap(({ name }, i) => [[names[i], name], [name, name]]));
    catalog = new HostMap(schemas.map(({ name, description, declaration }) => [name, { name, description, declaration }]));
    allTools = schemas.map(({ name, description }) => ({ name, description }));
    // The object stays the same, so a script can keep it.
    for (const name of keys(tools)) delete tools[name];
    // A real tool that has a helper's name keeps it.
    tools.search = searchTools;
    tools.call = callTool;
    tools.call_async = callAsync;
    tools.get_result = getResult;
    for (const [id, name] of canonical) tools[id] = invoke("tool", name);
  };
  const begin = (nextCall, args, declared) => {
    call = nextCall;
    set("args", args);
    if (agentRun) {
      set("agent", run);
      set("agents", agents);
    } else {
      delete host.agent;
      delete host.agents;
    }
    for (const name of declared) if (!(name in host)) set(name, undefined);
  };
  const settle = (seq, ok, value) => {
    const [resolve, reject, line] = get(seq);
    remove(seq);
    if (ok) {
      resolve(value);
    } else {
      const error = new ScriptError(value.error.message);
      error.error = value.error;
      error.stack = line ? `    at code-mode-script-${call}.js:${line}` : "";
      reject(error);
      return error;
    }
  };
  const end = () => {
    call = 0;
    pending.clear();
    asyncCalls.clear();
  };
  return { load, begin, settle, end };
}
