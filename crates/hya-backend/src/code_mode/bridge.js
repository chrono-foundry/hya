(enqueue, emit, [search, describe], args, schemas, names, agentRun) => {
  const { parse, stringify } = JSON;
  const ScriptError = Error;
  const HostPromise = Promise;
  const pending = new Map();
  const insert = pending.set.bind(pending);
  const remove = pending.delete.bind(pending);
  const get = pending.get.bind(pending);
  const JS = "code-mode-script.js";
  const stackLine = /code-mode-script\.js:(\d+)/;
  const locate = stackLine.exec.bind(stackLine);

  const display = (value) =>
    typeof value === "string" ? value : stringify(value) ?? "undefined";
  const invoke = (kind, name) => (input) => {
    const site = locate(new ScriptError().stack);
    if (!site) throw new ScriptError("could not locate the script call site");
    const raw = stringify(input);
    if (raw === undefined) parse("undefined");
    const seq = enqueue(kind, name, +site[1], raw);
    return new HostPromise((resolve, reject) => insert(seq, [resolve, reject, +site[1]]));
  };
  const tools = Object.create(null);
  for (let index = 0; index < schemas.length; index++) {
    tools[names[index]] = invoke("tool", schemas[index].name);
  }
  const catalog = new Map(schemas.map((schema) => [schema.name, schema]));
  const describeTool = catalog.get.bind(catalog);
  const searchTools = (query, options) => {
    const { limit = 8, namespace } = options ?? {};
    if (typeof query !== "string" || query.trim() === "") {
      throw new TypeError("searchTools needs a non-empty query string");
    }
    if (!Number.isInteger(limit) || limit <= 0) {
      throw new TypeError("searchTools limit must be a positive integer");
    }
    if (namespace !== undefined && typeof namespace !== "string") {
      throw new TypeError("searchTools namespace must be a string");
    }
    return parse(search(query, limit, namespace));
  };
  const describeNamespace = (name) => {
    if (typeof name !== "string") {
      throw new TypeError("describeNamespace needs a namespace name string");
    }
    const described = describe(name);
    return described === undefined ? undefined : parse(described);
  };
  Object.assign(globalThis, {
    args,
    tools,
    ALL_TOOLS: schemas.map(({ name, description }) => ({ name, description })),
    describeTool,
    searchTools,
    describeNamespace,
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
      const error = new ScriptError(value);
      error.stack = `    at ${JS}:${line}`;
      reject(error);
      return error;
    }
  };
}
