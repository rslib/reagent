// The agent profiles of the config folder: one Markdown file per agent, a
// front matter block of settings, then the role prompt.

import { readdirSync, readFileSync } from "node:fs";

// The keys a front matter block may hold.
const KEYS = new Set([
  "name",
  "description",
  "tools",
  "model",
  "provider",
  "permissions",
]);

// The keys a `permissions` block may hold.
const RULE_LISTS = new Set(["allow", "ask", "deny"]);

// A tool name as `--tools` takes it.
const TOOL = /^[A-Za-z0-9_.-]+$/;

// A profile name, which is also its file name.
const NAME = /^[A-Za-z0-9_-]+$/;

// One scalar: a quoted string, or the bare text trimmed.
function scalar(text) {
  const value = text.trim();
  if (value.startsWith('"')) {
    try {
      return JSON.parse(value);
    } catch {
      throw new Error(`bad quoted text ${value}`);
    }
  }
  if (value.startsWith("'")) {
    if (value.length < 2 || !value.endsWith("'")) {
      throw new Error(`bad quoted text ${value}`);
    }
    return value.slice(1, -1).replace(/''/g, "'");
  }
  return value;
}

// The items of a flow list such as `[a, "b, c"]`.
function flow(text) {
  const inner = text.trim().slice(1, -1);
  const items = [];
  let current = "";
  let quote = "";
  for (let at = 0; at < inner.length; at += 1) {
    const char = inner[at];
    if (quote !== "") {
      current += char;
      if (char === "\\" && quote === '"' && at + 1 < inner.length) {
        at += 1;
        current += inner[at];
      } else if (char === quote) {
        quote = "";
      }
    } else if (char === '"' || char === "'") {
      quote = char;
      current += char;
    } else if (char === ",") {
      items.push(current);
      current = "";
    } else {
      current += char;
    }
  }
  if (quote !== "") throw new Error(`unclosed quote in ${text.trim()}`);
  if (current.trim() !== "" || items.length > 0) items.push(current);
  return items.map((item) => {
    if (item.trim() === "") throw new Error(`empty item in ${text.trim()}`);
    return scalar(item);
  });
}

// The value after `key:` on one line, or `undefined` when a block follows.
function inline(text) {
  const value = text.trim();
  if (value === "") return undefined;
  if (value.startsWith("[")) {
    if (!value.endsWith("]")) throw new Error(`unclosed list ${value}`);
    return flow(value);
  }
  return scalar(value);
}

// `line` without a comment that starts the line.
function meaningful(line) {
  const trimmed = line.trim();
  return trimmed !== "" && !trimmed.startsWith("#");
}

// The settings of a front matter block: `key: value` lines, where a value is
// text, a `[a, b]` list or an indented block of `- item` lines or `key: value`
// lines one level deep.
function settings(lines) {
  const out = {};
  let at = 0;
  while (at < lines.length) {
    const line = lines[at];
    at += 1;
    if (!meaningful(line)) continue;
    if (/^\s/.test(line)) throw new Error(`unexpected indent: ${line.trim()}`);
    const colon = line.indexOf(":");
    if (colon < 0) throw new Error(`no colon in ${line.trim()}`);
    const key = line.slice(0, colon).trim();
    if (!KEYS.has(key)) {
      throw new Error(
        `unknown key ${key}; the keys are ${[...KEYS].join(", ")}`,
      );
    }
    if (Object.hasOwn(out, key)) throw new Error(`key ${key} is set twice`);
    const value = inline(line.slice(colon + 1));
    if (value !== undefined) {
      out[key] = value;
      continue;
    }
    const block = [];
    while (at < lines.length && (/^\s/.test(lines[at]) || !meaningful(lines[at]))) {
      if (meaningful(lines[at])) block.push(lines[at].trim());
      at += 1;
    }
    out[key] = nested(key, block);
  }
  return out;
}

// The value of an indented block: a list of `- item` lines, or a map of
// `key: value` lines.
function nested(key, block) {
  if (block.length === 0) return "";
  if (block.every((line) => line.startsWith("-"))) {
    return block.map((line) => scalar(line.slice(1)));
  }
  if (block.some((line) => line.startsWith("-"))) {
    throw new Error(`${key} mixes list items and keys`);
  }
  const map = {};
  for (const line of block) {
    const colon = line.indexOf(":");
    if (colon < 0) throw new Error(`no colon in ${line}`);
    const name = line.slice(0, colon).trim();
    if (Object.hasOwn(map, name)) throw new Error(`${key}.${name} is set twice`);
    const value = inline(line.slice(colon + 1));
    if (value === undefined) throw new Error(`${key}.${name} has no value`);
    map[name] = value;
  }
  return map;
}

// A text setting, or the reason it is wrong.
function text(value, key) {
  if (typeof value !== "string" || value.trim() === "") {
    throw new Error(`${key} must be text that is not empty`);
  }
  return value.trim();
}

// The `--tools` list of a `tools` setting: a comma list or a list.
function tools(value) {
  const names = Array.isArray(value)
    ? value
    : typeof value === "string"
      ? value.split(",")
      : [];
  const list = names.map((name) => String(name).trim()).filter((name) => name !== "");
  if (list.length === 0) throw new Error("tools must name one tool or more");
  for (const name of list) {
    if (!TOOL.test(name)) throw new Error(`tools: bad tool name ${name}`);
  }
  return list.join(",");
}

// The `permissions` of a session start, from a `permissions` block.
function permissions(value) {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new Error("permissions must be a block of allow, ask, deny and default");
  }
  const out = {};
  for (const [key, rules] of Object.entries(value)) {
    if (RULE_LISTS.has(key)) {
      const list = Array.isArray(rules) ? rules : [rules];
      if (list.some((rule) => typeof rule !== "string" || rule.trim() === "")) {
        throw new Error(`permissions.${key} must be a list of rules`);
      }
      out[key] = list.map((rule) => rule.trim());
    } else if (key === "default") {
      out.default = text(rules, "permissions.default");
    } else {
      throw new Error(
        `unknown key permissions.${key}; the keys are allow, ask, deny and default`,
      );
    }
  }
  return out;
}

// The profile a file holds, named `name` by its file, or the reason it is wrong.
export function parse(name, source) {
  const lines = source.replace(/\r\n/g, "\n").split("\n");
  if (lines[0].trim() !== "---") throw new Error("the file must start with a --- line");
  const end = lines.indexOf("---", 1);
  if (end < 0) throw new Error("the front matter has no closing --- line");
  const set = settings(lines.slice(1, end));
  if (set.name !== undefined && text(set.name, "name") !== name) {
    throw new Error(`name ${set.name} must match the file name ${name}`);
  }
  const role = lines.slice(end + 1).join("\n").trim();
  if (role === "") throw new Error("the role prompt after the front matter is empty");
  if (set.tools === undefined) throw new Error("tools is missing");
  const profile = {
    name,
    description: text(set.description, "description").split("\n")[0],
    tools: tools(set.tools),
    role,
  };
  if (set.model !== undefined) {
    const model = text(set.model, "model");
    if (model !== "inherit") profile.model = model;
  }
  if (set.provider !== undefined) profile.provider = text(set.provider, "provider");
  if (set.permissions !== undefined) profile.permissions = permissions(set.permissions);
  return profile;
}

// The profiles of the folder `dir`, and the files in it that are wrong, by
// name. A folder that is not there holds none.
export function load(dir) {
  const agents = new Map();
  const broken = new Map();
  let files;
  try {
    files = readdirSync(dir);
  } catch {
    return { agents, broken };
  }
  for (const file of files.sort()) {
    if (!file.endsWith(".md")) continue;
    const name = file.slice(0, -3);
    const path = `${dir}/${file}`;
    if (!NAME.test(name)) {
      broken.set(name, `${path}: the file name must use letters, digits, - and _ only`);
      continue;
    }
    try {
      agents.set(name, parse(name, readFileSync(path, "utf8")));
    } catch (error) {
      const reason = error && typeof error.message === "string" ? error.message : String(error);
      broken.set(name, `${path}: ${reason}`);
    }
  }
  return { agents, broken };
}
