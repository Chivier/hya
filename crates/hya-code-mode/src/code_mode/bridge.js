(enqueue, emit, args, schemas, names, namespaces, agentRun) => {
  const { parse, stringify } = JSON;
  const ScriptError = Error;
  const HostPromise = Promise;
  const pending = new Map();
  const asyncCalls = new Map();
  const insert = pending.set.bind(pending);
  const remove = pending.delete.bind(pending);
  const get = pending.get.bind(pending);
  const JS = "code-mode-script.js";
  const stackLine = /code-mode-script\.js:(\d+)/;
  const locate = stackLine.exec.bind(stackLine);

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
    if (Array.isArray(v)) { v.forEach((x) => argText(x, out)); return; }
    if (!v || typeof v !== "object") return;
    if (v.properties && typeof v.properties === "object") out.push(...Object.keys(v.properties));
    if (typeof v.description === "string") out.push(v.description);
    if (Array.isArray(v.enum)) out.push(...v.enum.filter((x) => typeof x === "string"));
    Object.values(v).forEach((x) => argText(x, out));
  };
  const summary = (d) => {
    const first = d.trim().split("\n\n")[0].replace(/\s+/g, " ");
    return first.length > 300 ? first.slice(0, 300) + "…" : first;
  };
  const freq = new Map();
  const docs = schemas.map((s, i) => {
    const parts = [s.name, s.description];
    argText(s.input_schema, parts);
    const terms = new Map();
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
  const avg = docs.reduce((a, d) => a + d.len, 0) / Math.max(docs.length, 1);
  const inNs = (d, w) => d.ns !== null && (d.ns === w || (d.ns.startsWith("mcp__") && d.ns.slice(5) === w));

  const display = (value) =>
    typeof value === "string" ? value : stringify(value) ?? "undefined";
  const schedule = (kind, name, input) => {
    // Queued arguments and results live outside the sandbox memory limit.
    if (pending.size >= 10000) throw new ScriptError("too many unfinished calls (10000); is an `await` missing?");
    const site = locate(new ScriptError().stack);
    if (!site) throw new ScriptError("could not locate the script call site");
    const raw = stringify(input);
    if (raw === undefined) parse("undefined");
    const seq = enqueue(kind, name, +site[1], raw);
    const promise = new HostPromise((resolve, reject) => insert(seq, [resolve, reject, +site[1]]));
    return { seq, promise };
  };
  const invoke = (kind, name) => (input) => schedule(kind, name, input).promise;
  const canonical = new Map(schemas.flatMap(({ name }, i) => [[names[i], name], [name, name]]));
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
    const handle = `code-mode-call:${seq}`;
    asyncCalls.set(handle, promise);
    return handle;
  };
  const getResult = async (handle) => {
    if (!asyncCalls.has(handle)) {
      throw new TypeError("tools.get_result needs a handle returned by tools.call_async");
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
  const catalog = new Map(schemas.map(({ name, description, declaration }) => [name, { name, description, declaration }]));
  const describeTool = catalog.get.bind(catalog);
  // `state` is the only cross-call storage exposed by the sandboxed session actor.
  // It deliberately remains a plain JavaScript object with no host capabilities.
  const state = globalThis.state && typeof globalThis.state === "object"
    ? globalThis.state
    : Object.create(null);
  const searchTools = (query, options) => {
    const { limit = 8, namespace } = options ?? {};
    if (typeof query !== "string" || query.trim() === "") throw new TypeError("searchTools needs a non-empty query string");
    if (!Number.isInteger(limit) || limit <= 0) throw new TypeError("searchTools limit must be a positive integer");
    if (namespace !== undefined && typeof namespace !== "string") throw new TypeError("searchTools namespace must be a string");
    const want = namespace !== undefined ? norm(namespace) : null;
    const ok = (i) => want === null || inNs(docs[i], want);
    const ranked = [];
    for (const w of query.split(/[\s,]+/).map(norm)) {
      for (let i = 0; i < docs.length; i++) if (ok(i) && docs[i].exact.includes(w) && !ranked.includes(i)) ranked.push(i);
    }
    const qTerms = [...new Set(tokens(query))];
    const scored = [];
    for (let i = 0; i < docs.length; i++) {
      if (!ok(i) || ranked.includes(i)) continue;
      let sc = 0;
      for (const t of qTerms) {
        const tf = docs[i].terms.get(t);
        if (!tf) continue;
        const df = freq.get(t);
        const idf = Math.log(1 + (docs.length - df + 0.5) / (df + 0.5));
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
  // A real tool that has a helper's name keeps it.
  const tools = Object.assign(Object.create(null), {
    search: searchTools,
    call: callTool,
    call_async: callAsync,
    get_result: getResult,
  });
  for (const [id, name] of canonical) tools[id] = invoke("tool", name);
  Object.assign(globalThis, {
    args,
    tools,
    ALL_TOOLS: schemas.map(({ name, description }) => ({ name, description })),
    describeTool,
    searchTools,
    describeNamespace,
    state,
    artifact,
    models: { classify: invoke("classify", "models.classify") },
    text: (value) => emit(false, display(value)),
    console: { log: (...values) => emit(true, values.map(display).join(" ")) },
  });
  if (agentRun) {
    const run = invoke("agent", "agents.run");
    Object.assign(globalThis, { agent: run, agents: { run } });
  }

  return (seq, ok, value) => {
    const [resolve, reject, line] = get(seq);
    remove(seq);
    if (ok) {
      resolve(value);
    } else {
      const error = new ScriptError(value.error.message);
      error.error = value.error;
      error.stack = `    at ${JS}:${line}`;
      reject(error);
      return error;
    }
  };
}
