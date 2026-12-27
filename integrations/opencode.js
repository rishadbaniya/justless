// Managed by Justless. OpenCode plugin.
import { execFile } from "node:child_process";

const GLOBAL = false;
const MAX_HOOK_STDIN_BYTES = 8 * 1024 * 1024;
const READONLY = [
  "affected", "code", "context", "discover", "expand", "filters", "find", "history", "log",
  "lookup", "map", "pack", "path", "query", "read", "recall", "resume", "review",
  "search", "stats",
];
const TOOL_DESCRIPTION =
  "Read this repository through Justless before reading files blindly. Pack builds " +
  "task context, map lists areas, hubs, communities and entry points, lookup ranks " +
  "code, docs and config for a question, query finds a symbol, its callers, references " +
  "or tests, path traces a relationship between two names, read with --outline shows " +
  "a file's structure, expand prints an exact span, code prints a source range, log " +
  "and search read an archived command run, recall restores a retired tool result, " +
  "affected lists dependents, review builds a PR review pack, filters inspects active " +
  "and built-in output filters, stats and discover report measured savings.";

const RUN_MARKER_RE = /(?:^|\n)\[justless run-[A-Za-z0-9]+(?:\]| · )/;
const RECALL_MARKER_RE = /(?:^|\n)\[justless recall [0-9a-f]{64}(?:\]| · )/;
const LONE_SURROGATE_RE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?:^|[^\uD800-\uDBFF])[\uDC00-\uDFFF]/;

const SECRET_DIRS = new Set([".ssh", ".gnupg", ".aws", ".docker", ".kube", ".git", "terraform.tfstate.d"]);
const SECRET_NAMES = new Set([
  ".envrc", ".netrc", "_netrc", ".npmrc", ".pypirc", ".pgpass", ".htpasswd",
  ".git-credentials", "kubeconfig", ".kubeconfig",
  "credentials", ".credentials", "credentials.json", "credentials.yaml", "credentials.yml",
  "credentials.toml", "credentials.xml", "credentials.db",
  "id_rsa", "id_dsa", "id_ecdsa", "id_ecdsa_sk",
  "id_ed25519", "id_ed25519_sk",
]);
const SECRET_EXTS = new Set(["pem", "key", "p12", "pfx", "jks", "keystore", "ppk", "tfvars", "tfstate", "kubeconfig"]);
const NON_SECRET_CODE_EXTS = new Set([
  "rs", "go", "py", "pyi", "ts", "tsx", "js", "jsx", "mjs", "cjs",
  "java", "kt", "kts", "scala", "cs", "rb", "php", "c", "h", "cc", "cpp", "hpp",
  "swift", "dart", "zig", "ex", "exs", "lua", "md", "markdown", "pub",
]);
const SECRET_KEY_PREFIXES = ["id_rsa", "id_ed25519", "id_ecdsa", "id_dsa"];
const FILE_READ_VALUE_FLAGS = new Set([
  "--match", "--filter", "--kind", "--after", "--depth", "--session",
  "--limit", "--budget", "--max-bytes", "--revision", "--from", "--to",
  "--shell-range", "--shell-object", "--shell-numbered", "--shell-session",
]);

const MAP_BLOCKED_FLAGS = new Set(["--html", "--out", "--serve", "--port", "--no-open"]);
const FILTERS_ALLOWED_SUBCOMMANDS = new Set(["list", "show", "check"]);

function binary() {
  const custom = process.env.JUSTLESS_BIN?.trim();
  return custom || "justless";
}

function disabled() {
  const value = process.env.JUSTLESS_DISABLE;
  return Boolean(value) && value !== "0";
}

function hasLoneSurrogate(text) {
  if (typeof text !== "string") return false;
  return typeof text.isWellFormed === "function"
    ? !text.isWellFormed()
    : LONE_SURROGATE_RE.test(text);
}

function isWellFormedValue(value, depth = 0) {
  if (depth > 8 || value == null) return true;
  if (typeof value === "string") return !hasLoneSurrogate(value);
  if (typeof value !== "object") return true;
  if (Array.isArray(value)) {
    return value.every((item) => isWellFormedValue(item, depth + 1));
  }
  for (const [k, v] of Object.entries(value)) {
    if (hasLoneSurrogate(k) || !isWellFormedValue(v, depth + 1)) return false;
  }
  return true;
}

function readPath(args) {
  if (typeof args === "string") {
    const trimmed = args.trim();
    if (trimmed.startsWith("{")) {
      try { args = JSON.parse(trimmed); }
      catch { return ""; }
    } else {
      return "";
    }
  }
  if (!args || typeof args !== "object") return "";
  for (const key of ["filePath", "file_path", "path", "AbsolutePath", "absolute_path", "file"]) {
    const val = args[key];
    if (typeof val === "string" && val.trim()) return val.trim();
  }
  return "";
}

function hasJustlessSegment(rawPath) {
  if (typeof rawPath !== "string" || !rawPath) return false;
  const cleaned = rawPath.trim().replace(/^file:\/\//i, "").replace(/\\/g, "/");
  return cleaned.split("/").some((part) => part.toLowerCase() === ".justless");
}

function pathArgCandidates(arg) {
  const raw = [arg];
  const eq = arg.indexOf("=");
  if (eq > 0 && arg.startsWith("-")) {
    raw.push(arg.slice(eq + 1));
  }
  const out = [];
  for (const item of raw) {
    out.push(item);
    const trimmed = item.trim().replace(/^file:\/\//i, "");
    const start = /^[a-zA-Z]:[\\/]/.test(trimmed) ? 2 : 0;
    const firstColon = trimmed.indexOf(":", start);
    if (firstColon > start) {
      out.push(trimmed.slice(0, firstColon));
    }
    const lastColon = trimmed.lastIndexOf(":");
    if (lastColon > start && lastColon !== firstColon) {
      out.push(trimmed.slice(0, lastColon));
    }
  }
  return out;
}

function hasTargetColon(arg) {
  const trimmed = arg.trim().replace(/^file:\/\//i, "");
  const start = /^[a-zA-Z]:[\\/]/.test(trimmed) ? 2 : 0;
  return trimmed.indexOf(":", start) > start;
}

function isSecretPath(rawPath) {
  if (typeof rawPath !== "string" || !rawPath) return false;
  const cleaned = rawPath.trim().replace(/^file:\/\//i, "").replace(/\\/g, "/");
  const parts = cleaned.split("/").filter((part) => part && part !== ".").map((part) => part.toLowerCase());
  if (!parts.length) return false;
  for (const part of parts) {
    if (SECRET_DIRS.has(part)) return true;
  }
  const name = parts[parts.length - 1];
  const dot = name.lastIndexOf(".");
  const ext = dot > 0 ? name.slice(dot + 1) : "";
  const isCodeExt = NON_SECRET_CODE_EXTS.has(ext);
  if (
    name.startsWith(".env")
    || (name.length > 4 && name.endsWith(".env"))
    || name.includes(".tfvars")
    || name.includes(".tfstate")
    || name.startsWith("terraform.tfstate")
    || ((ext === "yaml" || ext === "yml" || ext === "json") && name.includes("secret"))
    || (!isCodeExt && (
      name.startsWith("kubeconfig.")
      || name.startsWith("kubeconfig-")
      || name.startsWith("kubeconfig_")
      || name.endsWith("-kubeconfig")
      || name.endsWith("_kubeconfig")
      || SECRET_KEY_PREFIXES.some((prefix) => name.startsWith(prefix))
    ))
    || name.endsWith(".credentials.json")
    || name.endsWith("-credentials.json")
    || name.endsWith("_credentials.json")
    || (ext === "json" && (
      name.startsWith("service-account")
      || name.startsWith("service_account")
      || name.includes("-service-account")
      || name.includes("_service_account")
      || name.startsWith("client_secret")
    ))
  ) {
    return true;
  }
  if (SECRET_NAMES.has(name)) return true;
  return dot > 0 && SECRET_EXTS.has(ext);
}

const TARGET_TOOLS = new Set([
  "read", "read_file", "view_file",
  "bash", "run_command", "exec_command", "run_shell_command", "run_shell", "shell", "sh", "terminal",
  "grep", "grep_search", "search_file_content", "ripgrep", "rg",
  "glob", "find_by_name", "list_files",
]);

function toolFamily(tool) {
  if (tool === "read" || tool === "read_file" || tool === "view_file") return "read";
  if (tool === "bash" || tool === "shell" || tool === "sh" || tool === "terminal"
      || tool === "run_command" || tool === "exec_command"
      || tool === "run_shell_command" || tool === "run_shell") {
    return "bash";
  }
  if (tool === "grep" || tool === "grep_search" || tool === "search_file_content"
      || tool === "ripgrep" || tool === "rg") {
    return "grep";
  }
  if (tool === "glob" || tool === "find_by_name" || tool === "list_files") return "glob";
  return tool;
}

function callHook(directory, mode, payload, timeout = 10_000) {
  if (typeof directory !== "string" || !directory) return Promise.resolve();
  let body;
  try { body = JSON.stringify(payload); }
  catch { return Promise.resolve(); }
  if (Buffer.byteLength(body, "utf8") > MAX_HOOK_STDIN_BYTES) return Promise.resolve();
  const args = GLOBAL ? ["hook-opencode", mode, "--global"] : ["hook-opencode", mode];
  return new Promise((resolve) => {
    let settled = false;
    const done = (value) => {
      if (settled) return;
      settled = true;
      resolve(value);
    };
    let child;
    try {
      child = execFile(binary(), args, {
        cwd: directory, timeout, maxBuffer: 64 * 1024 * 1024, encoding: "utf8", windowsHide: true,
      }, (error, stdout) => {
        if (error || !stdout) return done();
        try { done(JSON.parse(stdout)); }
        catch { done(); }
      });
    } catch {
      return done();
    }
    child.on("error", () => done());
    child.stdin?.on("error", () => done());
    try { child.stdin?.end(body); }
    catch { done(); }
  });
}

function flagName(arg) {
  const eq = arg.indexOf("=");
  return eq === -1 ? arg : arg.slice(0, eq);
}

function runReadonly(directory, command, args, signal) {
  if (typeof directory !== "string" || !directory) {
    return Promise.reject(new Error("justless: missing workspace directory"));
  }
  if (typeof command !== "string" || !READONLY.includes(command)) {
    return Promise.reject(new Error(`justless: ${command} is not a read-only command`));
  }
  const list = Array.isArray(args) ? args : [];
  if (list.some((arg) => typeof arg !== "string")) {
    return Promise.reject(new Error("justless: args must be strings"));
  }
  if (list.some((arg) => flagName(arg) === "--unredacted")) {
    return Promise.reject(new Error("justless: --unredacted is not available through this tool"));
  }
  if (list.some((arg) => pathArgCandidates(arg).some(hasJustlessSegment))) {
    return Promise.reject(new Error("justless: .justless/ state paths are not available through this tool"));
  }
  if (command === "read" || command === "expand" || command === "code") {
    let afterDashDash = false;
    let skipValue = false;
    const positionals = [];
    for (const arg of list) {
      if (skipValue) {
        skipValue = false;
        continue;
      }
      if (!afterDashDash) {
        if (arg === "--") {
          afterDashDash = true;
          continue;
        }
        if (arg.startsWith("-")) {
          const name = flagName(arg);
          if (FILE_READ_VALUE_FLAGS.has(name)) {
            if (!arg.includes("=")) skipValue = true;
            continue;
          }
          const eq = arg.indexOf("=");
          if (eq > 0 && pathArgCandidates(arg.slice(eq + 1)).some(isSecretPath)) {
            return Promise.reject(new Error("justless: secret files are not available through this tool"));
          }
          continue;
        }
      }
      positionals.push(arg);
    }
    const multiExpand = command === "expand"
      && (positionals.length > 2 || positionals.some(hasTargetColon));
    for (let i = 0; i < positionals.length; i += 1) {
      const checkPositional = command !== "expand" || i === 0 || multiExpand;
      if (checkPositional && pathArgCandidates(positionals[i]).some(isSecretPath)) {
        return Promise.reject(new Error("justless: secret files are not available through this tool"));
      }
    }
  }
  if (command === "map") {
    for (const arg of list) {
      if (arg === "--") break;
      const flag = flagName(arg);
      if (MAP_BLOCKED_FLAGS.has(flag)) {
        return Promise.reject(new Error(`justless: ${flag} is not available through this tool`));
      }
    }
  }
  if (command === "filters") {
    const firstPositional = list.find((arg) => !arg.startsWith("-"));
    if (firstPositional !== undefined && !FILTERS_ALLOWED_SUBCOMMANDS.has(firstPositional)) {
      return Promise.reject(new Error(`justless: filters ${firstPositional} is not available through this tool`));
    }
  }
  return new Promise((resolve, reject) => {
    try {
      execFile(binary(), ["--root", directory, command, ...list], {
        timeout: 30_000, maxBuffer: 64 * 1024 * 1024, encoding: "utf8", signal, windowsHide: true,
      }, (error, stdout, stderr) => {
        if (error) return reject(new Error((stderr || error.message).trim() || "justless failed"));
        resolve(stdout);
      });
    } catch (error) {
      reject(new Error(error?.message || "justless failed"));
    }
  });
}

async function isActive(directory) {
  if (typeof directory !== "string" || !directory) return false;
  if (!GLOBAL) return true;
  if (disabled()) return false;
  const reply = await callHook(directory, "check", { cwd: directory }, 5000);
  return reply?.active === true;
}

function isAlreadyCompacted(text) {
  return text.startsWith("[justless ")
    || text.startsWith("[justless]")
    || (text.includes("[justless run-") && RUN_MARKER_RE.test(text))
    || (text.includes("[justless recall ") && RECALL_MARKER_RE.test(text));
}

function mayCompact(tool, text) {
  if (typeof text !== "string" || !text) return false;
  if (isAlreadyCompacted(text) || hasLoneSurrogate(text)) return false;
  if (tool === "bash" || tool === "shell") return Buffer.byteLength(text, "utf8") >= 128;
  if (tool === "read") return text.length >= 512 && !text.includes("\0");
  if (tool === "grep" || tool === "glob") return text.length >= 1024;
  return false;
}

async function compactTool(directory, payload) {
  if (disabled() || !mayCompact(payload.tool, payload.output)) return;
  if ((payload.tool === "read" || payload.tool === "grep" || payload.tool === "glob")
      && isSecretPath(readPath(payload.input))) {
    return;
  }
  const reply = await callHook(directory, "after-tool", { cwd: directory, ...payload });
  const next = reply?.output;
  return typeof next === "string" && next.length > 0 && next.length < payload.output.length
    ? next : undefined;
}

function shouldMask(entries) {
  const cutoff = Math.max(0, entries.length - 3);
  const seenText = new Set();
  const toolLarge = new Set();
  for (let i = 0; i < entries.length; i += 1) {
    const { retirable, text, tool } = entries[i];
    if (!retirable) continue;
    const family = tool ? toolFamily(tool) : "";
    if (family && toolLarge.has(family)) return true;
    if (text.length < 256) continue;
    if (i < cutoff || seenText.has(text)) return true;
    seenText.add(text);
    if (family) toolLarge.add(family);
  }
  return false;
}

function formatModel(model, fallbackProvider) {
  if (typeof model === "string") {
    const trimmed = model.trim();
    return trimmed || undefined;
  }
  if (!model || typeof model !== "object") return undefined;
  const provider = model.providerID || model.provider || fallbackProvider;
  const id = model.modelID || model.id;
  if (typeof provider === "string" && provider && typeof id === "string" && id) {
    return `${provider}/${id}`;
  }
  if (typeof id === "string" && id.includes("/")) return id;
  return undefined;
}

function selectedModelV1(messages) {
  if (!Array.isArray(messages)) return undefined;
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const info = messages[i]?.info;
    if (info?.role === "user") {
      const model = formatModel(info.model);
      if (model) return model;
    }
  }
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const info = messages[i]?.info;
    if (info?.role === "assistant") {
      const model = formatModel(info);
      if (model) return model;
    }
  }
  return undefined;
}

function hasMetaError(metadata) {
  return Boolean(metadata?.error) || Boolean(metadata?.isError);
}

function hasNonzeroExit(metadata) {
  const exit = metadata?.exit;
  return typeof exit === "number" && exit !== 0;
}

async function createV1({ directory } = {}) {
  if (!(await isActive(directory))) return {};
  const hooks = {
    "tool.execute.after": async (input, output) => {
      try {
        if (disabled() || typeof output?.output !== "string" || !output.output) return;
        const tool = String(input?.tool ?? "").trim().toLowerCase();
        const args = input?.args && typeof input.args === "object" ? input.args : {};
        const metadata = output.metadata;
        if (tool === "bash" || tool === "shell") {
          const exit = metadata && "exit" in metadata ? metadata.exit : metadata?.exitCode;
          if (typeof args.command !== "string"
              || !args.command.trim()
              || !Number.isInteger(exit)
              || metadata?.truncated === true
              || metadata?.status === "running"
              || hasMetaError(metadata)) {
            return;
          }
        } else if (tool === "read") {
          if (hasMetaError(metadata)
              || metadata?.truncated === true
              || hasNonzeroExit(metadata)
              || args.allow_large === true
              || args.allow_large === "true"
              || args.pages != null
              || isSecretPath(readPath(args))) {
            return;
          }
        } else if (tool === "grep" || tool === "glob") {
          if (hasMetaError(metadata) || metadata?.truncated === true || hasNonzeroExit(metadata)) {
            return;
          }
        } else {
          return;
        }
        const next = await compactTool(directory, {
          tool,
          session_id: input?.sessionID,
          input: args,
          output: output.output,
          metadata,
        });
        if (next !== undefined) output.output = next;
      } catch {}
    },
    "experimental.chat.messages.transform": async (_input, { messages } = {}) => {
      try {
        if (disabled() || !Array.isArray(messages)) return;
        const model = selectedModelV1(messages);
        if (!model) return;
        const boundary = cacheBoundary(messages, "parts");
        const strictSameMsg = isAnthropicModel(model) || hasExplicitAnthropicCache(messages);
        const locs = [];
        for (const [i, message] of messages.entries()) {
          if (message?.info?.role !== "assistant") continue;
          for (const [j, part] of (message.parts ?? []).entries()) {
            if (part?.type === "tool" && ["completed", "error"].includes(part.state?.status)) {
              locs.push({ i, j, part });
            }
          }
        }
        const entries = locs.map(({ i, j, part }) => {
          const tool = String(part.tool ?? "").trim().toLowerCase();
          const family = toolFamily(tool);
          const toolInput = part.state.input !== undefined ? part.state.input : part.input;
          const secretAccess = (family === "read" || family === "grep" || family === "glob")
            && isSecretPath(readPath(toolInput));
          const cacheProtected = isCacheProtected(boundary, strictSameMsg, i, j)
            || hasDirectCacheControl(messages[i])
            || hasCacheControl(messages[i]?.info)
            || hasCacheControl(part);
          const reasoningProtected = hasProtectedReasoning(part) || hasProtectedReasoning(part.state);
          const retirable = part.state.status === "completed"
            && !secretAccess
            && !cacheProtected
            && !reasoningProtected
            && !part.state.attachments?.length
            && typeof part.state.output === "string"
            && !part.state.output.startsWith("[justless recall ")
            && !hasLoneSurrogate(part.state.output);
          return {
            retirable,
            text: retirable ? part.state.output : "",
            tool,
          };
        });
        if (!shouldMask(entries)) return;
        const parts = locs.map(({ part }, k) => {
          const { retirable, text, tool } = entries[k];
          const state = { status: part.state.status, output: text };
          const toolInput = part.state.input !== undefined ? part.state.input : part.input;
          if (retirable && TARGET_TOOLS.has(tool) && toolInput !== undefined && isWellFormedValue(toolInput)) {
            state.input = toolInput;
          }
          if (!retirable && part.state.attachments?.length) state.attachments = [true];
          return { type: "tool", callID: part.callID, tool: part.tool, state };
        });
        const reply = await callHook(
          directory, "mask", { cwd: directory, model, messages: [{ info: { role: "assistant" }, parts }] }, 5000,
        );
        const masked = reply?.messages?.[0]?.parts;
        if (!Array.isArray(masked) || masked.length !== locs.length) return;
        for (const [k, { i, j, part }] of locs.entries()) {
          if (!entries[k].retirable) continue;
          const output = masked[k]?.state?.output;
          if (typeof output !== "string" || output === entries[k].text) continue;
          const updated = [...messages[i].parts];
          updated[j] = { ...part, state: { ...part.state, output } };
          messages[i] = { ...messages[i], parts: updated };
        }
      } catch {}
    },
  };
  try {
    const { tool } = await import("@opencode-ai/plugin");
    hooks.tool = {
      justless: tool({
        description: TOOL_DESCRIPTION,
        args: {
          command: tool.schema.enum(READONLY),
          args: tool.schema.array(tool.schema.string()).optional(),
        },
        execute: ({ command, args }) => runReadonly(directory, command, args),
      }),
    };
  } catch {}
  return hooks;
}

function readV2Content(content) {
  if (typeof content === "string") return { text: content, asArray: false };
  if (Array.isArray(content) && content.length === 1 && content[0]?.type === "text" && typeof content[0].text === "string") {
    return { text: content[0].text, asArray: true };
  }
}

function isAnthropicModel(model) {
  return typeof model === "string" && /(?:^|[/:._-])(anthropic|claude)(?:$|[/:._-])/i.test(model);
}

function hasNonEmptyField(node, key) {
  const val = node?.[key];
  if (val == null) return false;
  if (typeof val === "string") return val.length > 0;
  if (Array.isArray(val)) return val.length > 0;
  return true;
}

function hasProtectedReasoning(node, depth = 0) {
  if (depth > 6 || !node || typeof node !== "object") return false;
  if (
    node.type === "thinking"
    || node.type === "redacted_thinking"
    || node.type === "reasoning"
    || node.thought === true
    || hasNonEmptyField(node, "thoughtSignature")
    || hasNonEmptyField(node, "thought_signature")
    || hasNonEmptyField(node, "signature")
    || hasNonEmptyField(node, "encrypted_content")
    || hasNonEmptyField(node, "reasoning_details")
    || hasNonEmptyField(node, "thinking_blocks")
    || hasNonEmptyField(node, "reasoningEncryptedContent")
  ) {
    return true;
  }
  if (Array.isArray(node)) {
    return node.some((item) => hasProtectedReasoning(item, depth + 1));
  }
  for (const key of ["providerOptions", "providerMetadata", "metadata", "anthropic", "google", "openai"]) {
    const child = node[key];
    if (child && typeof child === "object" && hasProtectedReasoning(child, depth + 1)) {
      return true;
    }
  }
  return false;
}

function hasDirectCacheControl(node) {
  if (!node || typeof node !== "object") return false;
  return node.cache_control != null
    || node.cacheControl != null
    || node.providerOptions?.anthropic?.cacheControl != null
    || node.providerOptions?.anthropic?.cache_control != null
    || node.providerMetadata?.anthropic?.cacheControl != null
    || node.providerMetadata?.anthropic?.cache_control != null
    || node.metadata?.anthropic?.cacheControl != null
    || node.metadata?.anthropic?.cache_control != null
    || node.metadata?.cache_control != null
    || node.metadata?.cacheControl != null
    || node.providerOptions?.bedrock?.cachePoint != null
    || node.providerMetadata?.bedrock?.cachePoint != null;
}

function hasExplicitAnthropicCache(node, depth = 0) {
  if (depth > 8 || !node || typeof node !== "object") return false;
  if (
    node.providerOptions?.anthropic?.cacheControl != null
    || node.providerOptions?.anthropic?.cache_control != null
    || node.providerMetadata?.anthropic?.cacheControl != null
    || node.providerMetadata?.anthropic?.cache_control != null
    || node.metadata?.anthropic?.cacheControl != null
    || node.metadata?.anthropic?.cache_control != null
    || node.providerOptions?.bedrock?.cachePoint != null
    || node.providerMetadata?.bedrock?.cachePoint != null
  ) {
    return true;
  }
  if (Array.isArray(node)) {
    return node.some((item) => hasExplicitAnthropicCache(item, depth + 1));
  }
  for (const val of Object.values(node)) {
    if (val && typeof val === "object" && hasExplicitAnthropicCache(val, depth + 1)) return true;
  }
  return false;
}

function hasCacheControl(node, depth = 0) {
  if (depth > 8 || !node || typeof node !== "object") return false;
  if (hasDirectCacheControl(node)) return true;
  if (Array.isArray(node)) {
    return node.some((item) => hasCacheControl(item, depth + 1));
  }
  for (const val of Object.values(node)) {
    if (val && typeof val === "object" && hasCacheControl(val, depth + 1)) return true;
  }
  return false;
}

function cacheBoundary(messages, itemsKey) {
  let lastMsg = -1;
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    if (hasCacheControl(messages[i])) {
      lastMsg = i;
      break;
    }
  }
  if (lastMsg === -1) return null;
  const msg = messages[lastMsg];
  const direct = hasDirectCacheControl(msg) || hasCacheControl(msg?.info);
  let lastItem = -1;
  if (!direct && Array.isArray(msg?.[itemsKey])) {
    const items = msg[itemsKey];
    for (let j = items.length - 1; j >= 0; j -= 1) {
      if (hasCacheControl(items[j])) {
        lastItem = j;
        break;
      }
    }
  }
  return { lastMsg, direct, lastItem };
}

function isCacheProtected(boundary, strictSameMsg, i, j) {
  if (!boundary) return false;
  if (i < boundary.lastMsg) return true;
  if (i > boundary.lastMsg) return false;
  if (boundary.direct || boundary.lastItem === -1) return true;
  return strictSameMsg && j <= boundary.lastItem;
}

function readV2Result(result, part) {
  if (
    !result
    || typeof result !== "object"
    || hasCacheControl(part)
    || hasCacheControl(result)
    || hasProtectedReasoning(part)
    || hasProtectedReasoning(result)
  ) {
    return { retirable: false, text: "", kind: "other" };
  }
  if ((result.type === "text" || result.type === "json") && typeof result.value === "string") {
    const retirable = !result.value.startsWith("[justless recall ") && !hasLoneSurrogate(result.value);
    return { retirable, text: retirable ? result.value : "", kind: "value" };
  }
  if (result.type === "content" && Array.isArray(result.value) && result.value.length === 1
      && result.value[0]?.type === "text" && typeof result.value[0].text === "string"
      && !hasCacheControl(result.value[0])
      && !hasProtectedReasoning(result.value[0])) {
    const text = result.value[0].text;
    const retirable = !text.startsWith("[justless recall ") && !hasLoneSurrogate(text);
    return { retirable, text: retirable ? text : "", kind: "content" };
  }
  return { retirable: false, text: "", kind: "other" };
}

async function setupV2(ctx) {
  const directory = ctx?.location?.directory;
  if (!(await isActive(directory))) return;

  if (typeof ctx?.tool?.hook === "function") {
    await ctx.tool.hook("execute.after", async (event) => {
      try {
        if (disabled() || event?.status !== "completed" || !event.result) return;
        if (hasCacheControl(event.result) || hasProtectedReasoning(event.result)) return;
        const body = readV2Content(event.result.content);
        if (!body || !body.text) return;
        if (body.asArray && (hasCacheControl(event.result.content[0]) || hasProtectedReasoning(event.result.content[0]))) {
          return;
        }
        const tool = String(event.tool ?? "").trim().toLowerCase();
        const input = event.input && typeof event.input === "object" ? event.input : {};
        const metadata = event.result.metadata;
        const structured = event.result.output;
        if (tool === "shell" || tool === "bash") {
          const exit = structured && typeof structured === "object" && "exitCode" in structured
            ? structured.exitCode
            : metadata?.exit;
          if (typeof input.command !== "string"
              || !input.command.trim()
              || !Number.isInteger(exit)
              || structured?.shellID != null
              || structured?.truncated === true
              || metadata?.truncated === true
              || metadata?.status === "running"
              || hasMetaError(metadata)) {
            return;
          }
        } else if (tool === "read") {
          if (structured?.type !== "text"
              || hasMetaError(metadata)
              || hasNonzeroExit(metadata)
              || input.allow_large === true
              || input.allow_large === "true"
              || input.pages != null
              || (structured.next != null && input.offset == null && input.limit == null)
              || isSecretPath(readPath(input))) {
            return;
          }
        } else if (tool === "grep" || tool === "glob") {
          if (hasMetaError(metadata) || metadata?.truncated === true || hasNonzeroExit(metadata)) {
            return;
          }
        } else {
          return;
        }
        const next = await compactTool(directory, {
          tool,
          session_id: event.sessionID,
          input,
          output: body.text,
          metadata,
          structured_output: structured,
        });
        if (next !== undefined) {
          event.result = {
            ...event.result,
            content: body.asArray ? [{ ...event.result.content[0], text: next }] : next,
          };
        }
      } catch {}
    });
  }

  if (typeof ctx?.session?.hook === "function") {
    await ctx.session.hook("context", async (event) => {
      try {
        if (disabled() || !Array.isArray(event?.messages)) return;
        const model = formatModel(event.model);
        if (!model) return;
        const boundary = cacheBoundary(event.messages, "content");
        const strictSameMsg = isAnthropicModel(model) || hasExplicitAnthropicCache(event.messages);
        const calls = new Map();
        const locs = [];
        for (const [i, message] of event.messages.entries()) {
          if (!Array.isArray(message?.content)) continue;
          if (message.role === "assistant") {
            for (const part of message.content) {
              const callId = typeof part?.id === "string" ? part.id
                : typeof part?.toolCallId === "string" ? part.toolCallId : undefined;
              if (part?.type === "tool-call" && callId) calls.set(callId, part);
            }
          } else if (message.role === "tool") {
            for (const [j, part] of message.content.entries()) {
              const callId = typeof part?.id === "string" ? part.id
                : typeof part?.toolCallId === "string" ? part.toolCallId : undefined;
              if (part?.type === "tool-result" && callId) locs.push({ i, j, part, callId });
            }
          }
        }
        const entries = locs.map(({ i, j, part, callId }) => {
          const call = calls.get(callId);
          const name = part.name ?? part.toolName ?? call?.name ?? call?.toolName ?? "";
          const tool = String(name).trim().toLowerCase();
          const family = toolFamily(tool);
          const callInput = call
            ? (call.input !== undefined ? call.input : (call.args !== undefined ? call.args : call.arguments))
            : undefined;
          if ((family === "read" || family === "grep" || family === "glob")
              && isSecretPath(readPath(callInput))) {
            return { retirable: false, text: "", kind: "other", tool };
          }
          if (isCacheProtected(boundary, strictSameMsg, i, j)
              || hasDirectCacheControl(event.messages[i])) {
            return { retirable: false, text: "", kind: "other", tool };
          }
          return {
            ...readV2Result(part.result, part),
            tool,
          };
        });
        if (!shouldMask(entries)) return;
        const callParts = [];
        const resultParts = locs.map(({ part, callId }, k) => {
          const { retirable, text, kind, tool } = entries[k];
          const partName = part.name ?? part.toolName;
          if (!retirable) {
            return { type: "tool-result", id: callId, name: partName, result: { type: "error", value: "" } };
          }
          const call = calls.get(callId);
          if (call) {
            const entry = { type: "tool-call", id: callId, name: call.name ?? call.toolName };
            const callInput = call.input !== undefined ? call.input : call.args;
            if (TARGET_TOOLS.has(tool) && callInput !== undefined && isWellFormedValue(callInput)) {
              entry.input = callInput;
            }
            callParts.push(entry);
          }
          const result = kind === "content"
            ? { type: "content", value: [{ type: "text", text }] }
            : { type: part.result.type, value: text };
          return { type: "tool-result", id: callId, name: partName, result };
        });
        const reply = await callHook(directory, "mask", {
          cwd: directory,
          model,
          messages: [
            { role: "assistant", content: callParts },
            { role: "tool", content: resultParts },
          ],
        }, 5000);
        const masked = reply?.messages?.[1]?.content;
        if (!Array.isArray(masked) || masked.length !== locs.length) return;
        for (const [k, { i, j, part }] of locs.entries()) {
          const { retirable, text, kind } = entries[k];
          if (!retirable) continue;
          const next = kind === "content" ? masked[k]?.result?.value?.[0]?.text : masked[k]?.result?.value;
          if (typeof next !== "string" || next === text) continue;
          const updated = [...event.messages[i].content];
          const result = kind === "content"
            ? { ...part.result, value: [{ ...part.result.value[0], text: next }] }
            : { ...part.result, value: next };
          updated[j] = { ...part, result };
          event.messages[i] = { ...event.messages[i], content: updated };
        }
      } catch {}
    });
  }

  if (typeof ctx?.tool?.transform === "function") {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "justless",
        options: { codemode: false },
        description: TOOL_DESCRIPTION,
        input: {
          type: "object",
          properties: {
            command: { type: "string", enum: READONLY },
            args: { type: "array", items: { type: "string" } },
          },
          required: ["command"],
          additionalProperties: false,
        },
        async execute({ command, args }, context) {
          return { content: await runReadonly(directory, command, args, context?.signal) };
        },
      });
    });
  }
}

export default {
  id: GLOBAL ? "justless.global" : "justless",
  setup: setupV2,
  server: createV1,
};
