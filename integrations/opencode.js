// Managed by Justless. OpenCode plugin.
import { execFile } from "node:child_process";

const GLOBAL = false;
const READONLY = [
  "affected", "code", "context", "discover", "expand", "find", "history", "log",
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
  "affected lists dependents, review builds a PR review pack, stats and discover report measured savings.";

function binary() {
  return process.env.JUSTLESS_BIN || "justless";
}

function disabled() {
  const value = process.env.JUSTLESS_DISABLE;
  return Boolean(value) && value !== "0";
}

const TARGET_TOOLS = new Set([
  "read", "read_file", "view_file",
  "bash", "run_command", "exec_command", "shell", "sh", "terminal",
  "grep", "grep_search", "ripgrep", "rg",
  "glob", "find_by_name", "list_files",
]);

function callHook(directory, mode, payload, timeout = 10_000) {
  let body;
  try { body = JSON.stringify(payload); }
  catch { return Promise.resolve(); }
  const args = GLOBAL ? ["hook-opencode", mode, "--global"] : ["hook-opencode", mode];
  return new Promise((resolve) => {
    const child = execFile(binary(), args, {
      cwd: directory, timeout, maxBuffer: 64 * 1024 * 1024, encoding: "utf8",
    }, (error, stdout) => {
      if (error || !stdout) return resolve();
      try { resolve(JSON.parse(stdout)); }
      catch { resolve(); }
    });
    child.stdin?.on("error", () => resolve());
    child.stdin?.end(body);
  });
}

function runReadonly(directory, command, args, signal) {
  const list = Array.isArray(args) ? args : [];
  if (!READONLY.includes(command)) {
    return Promise.reject(new Error(`justless: ${command} is not a read-only command`));
  }
  if (list.some((arg) => arg === "--unredacted" || arg.startsWith("--unredacted="))) {
    return Promise.reject(new Error("justless: --unredacted is not available through this tool"));
  }
  return new Promise((resolve, reject) => {
    execFile(binary(), ["--root", directory, command, ...list], {
      timeout: 30_000, maxBuffer: 64 * 1024 * 1024, encoding: "utf8", signal,
    }, (error, stdout, stderr) => {
      if (error) return reject(new Error((stderr || error.message).trim() || "justless failed"));
      resolve(stdout);
    });
  });
}

async function isActive(directory) {
  if (!GLOBAL) return true;
  if (disabled() || !directory) return false;
  const reply = await callHook(directory, "check", { cwd: directory }, 5000);
  return reply?.active === true;
}

function mayCompact(tool, text) {
  if (typeof text !== "string" || !text) return false;
  if (text.startsWith("[justless ") || text.startsWith("[justless]")) return false;
  if (tool === "bash" || tool === "shell") return true;
  if (tool === "read") return text.length >= 512;
  if (tool === "grep" || tool === "glob") return text.length >= 1024;
  return false;
}

async function compactTool(directory, payload) {
  if (disabled() || !mayCompact(payload.tool, payload.output)) return;
  const reply = await callHook(directory, "after-tool", { cwd: directory, ...payload });
  const next = reply?.output;
  return typeof next === "string" && next.length < payload.output.length ? next : undefined;
}

function shouldMask(entries) {
  const cutoff = Math.max(0, entries.length - 3);
  const seenText = new Set();
  const toolLarge = new Set();
  for (let i = 0; i < entries.length; i += 1) {
    const { retirable, text, tool } = entries[i];
    if (!retirable) continue;
    if (tool && toolLarge.has(tool)) return true;
    if (text.length < 256) continue;
    if (i < cutoff || seenText.has(text)) return true;
    seenText.add(text);
    if (tool) toolLarge.add(tool);
  }
  return false;
}

function selectedModelV1(messages) {
  for (const message of [...(messages ?? [])].reverse()) {
    const info = message?.info;
    if (info?.role === "user" && info.model?.providerID && info.model?.modelID) {
      return `${info.model.providerID}/${info.model.modelID}`;
    }
  }
  for (const message of [...(messages ?? [])].reverse()) {
    const info = message?.info;
    if (info?.role === "assistant" && info.providerID && info.modelID) {
      return `${info.providerID}/${info.modelID}`;
    }
  }
}

async function createV1({ directory }) {
  if (!(await isActive(directory))) return {};
  const hooks = {
    "tool.execute.after": async (input, output) => {
      try {
        if (disabled() || typeof output?.output !== "string" || !output.output) return;
        const tool = String(input?.tool ?? "").toLowerCase();
        if (tool === "bash" || tool === "shell") {
          const exit = output.metadata?.exit;
          if (typeof input?.args?.command !== "string"
              || !Number.isInteger(exit)
              || output.metadata?.truncated === true
              || output.metadata?.status === "running"
              || Boolean(output.metadata?.error)
              || Boolean(output.metadata?.isError)) {
            return;
          }
        }
        const next = await compactTool(directory, {
          tool,
          session_id: input?.sessionID,
          input: input?.args,
          output: output.output,
          metadata: output.metadata,
        });
        if (next !== undefined) output.output = next;
      } catch {}
    },
    "experimental.chat.messages.transform": async (_input, { messages }) => {
      try {
        if (disabled()) return;
        const model = selectedModelV1(messages);
        if (!model) return;
        const locs = [];
        for (const [i, message] of (messages ?? []).entries()) {
          if (message?.info?.role !== "assistant") continue;
          for (const [j, part] of (message.parts ?? []).entries()) {
            if (part?.type === "tool" && ["completed", "error"].includes(part.state?.status)) {
              locs.push({ i, j, part });
            }
          }
        }
        const entries = locs.map(({ part }) => {
          const retirable = part.state.status === "completed"
            && !part.state.attachments?.length
            && typeof part.state.output === "string"
            && !part.state.output.startsWith("[justless recall ");
          return { retirable, text: retirable ? part.state.output : "", tool: String(part.tool ?? "").toLowerCase() };
        });
        if (!shouldMask(entries)) return;
        const parts = locs.map(({ part }, k) => {
          const { retirable, text, tool } = entries[k];
          const state = { status: part.state.status, output: text };
          if (retirable && TARGET_TOOLS.has(tool) && part.state.input !== undefined) state.input = part.state.input;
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

function readV2Result(result) {
  if (!result || typeof result !== "object") return { retirable: false, text: "", kind: "other" };
  if ((result.type === "text" || result.type === "json") && typeof result.value === "string") {
    return { retirable: !result.value.startsWith("[justless recall "), text: result.value, kind: "value" };
  }
  if (result.type === "content" && Array.isArray(result.value) && result.value.length === 1
      && result.value[0]?.type === "text" && typeof result.value[0].text === "string") {
    const text = result.value[0].text;
    return { retirable: !text.startsWith("[justless recall "), text, kind: "content" };
  }
  return { retirable: false, text: "", kind: "other" };
}

async function setupV2(ctx) {
  const directory = ctx?.location?.directory;
  if (!directory || !(await isActive(directory))) return;

  await ctx.tool.hook("execute.after", async (event) => {
    try {
      if (disabled() || event?.status !== "completed" || !event.result) return;
      const body = readV2Content(event.result.content);
      if (!body || !body.text) return;
      const tool = String(event.tool ?? "").toLowerCase();
      if (tool === "shell" || tool === "bash") {
        const exit = event.result.output?.exitCode ?? event.result.metadata?.exit;
        if (typeof event.input?.command !== "string"
            || !Number.isInteger(exit)
            || event.result.output?.shellID != null
            || event.result.output?.truncated === true
            || event.result.metadata?.truncated === true
            || event.result.metadata?.status === "running"
            || Boolean(event.result.metadata?.error)
            || Boolean(event.result.metadata?.isError)) {
          return;
        }
      } else if (tool === "read" && event.result.output?.type !== "text") {
        return;
      }
      const next = await compactTool(directory, {
        tool,
        session_id: event.sessionID,
        input: event.input,
        output: body.text,
        metadata: event.result.metadata,
        structured_output: event.result.output,
      });
      if (next !== undefined) {
        event.result = { ...event.result, content: body.asArray ? [{ type: "text", text: next }] : next };
      }
    } catch {}
  });

  await ctx.session.hook("context", async (event) => {
    try {
      if (disabled() || !Array.isArray(event?.messages)) return;
      const model = event.model?.providerID && event.model?.id
        ? `${event.model.providerID}/${event.model.id}` : undefined;
      if (!model) return;
      const calls = new Map();
      const locs = [];
      for (const [i, message] of event.messages.entries()) {
        if (!Array.isArray(message?.content)) continue;
        if (message.role === "assistant") {
          for (const part of message.content) {
            if (part?.type === "tool-call" && typeof part.id === "string") calls.set(part.id, part);
          }
        } else if (message.role === "tool") {
          for (const [j, part] of message.content.entries()) {
            if (part?.type === "tool-result" && typeof part.id === "string") locs.push({ i, j, part });
          }
        }
      }
      const entries = locs.map(({ part }) => ({
        ...readV2Result(part.result),
        tool: String(part.name ?? calls.get(part.id)?.name ?? "").toLowerCase(),
      }));
      if (!shouldMask(entries)) return;
      const callParts = [];
      const resultParts = locs.map(({ part }, k) => {
        const { retirable, text, kind, tool } = entries[k];
        if (!retirable) {
          return { type: "tool-result", id: part.id, name: part.name, result: { type: "error", value: "" } };
        }
        const call = calls.get(part.id);
        if (call) {
          const entry = { type: "tool-call", id: call.id, name: call.name };
          if (TARGET_TOOLS.has(tool) && call.input !== undefined) entry.input = call.input;
          callParts.push(entry);
        }
        const result = kind === "content"
          ? { type: "content", value: [{ type: "text", text }] }
          : { type: part.result.type, value: text };
        return { type: "tool-result", id: part.id, name: part.name, result };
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

export default {
  id: GLOBAL ? "justless.global" : "justless",
  setup: setupV2,
  server: createV1,
};
