// A task plugin: hands a self-contained job to a helper session and answers
// what that helper said. See docs/plugin-sessions.md.

import process from "node:process";

import { load } from "./agents.js";

// The last words of every helper's role: its last message is the whole answer.
const ANSWER =
  "Your last message is the whole answer the caller gets: it does not see your " +
  "tool output, so put every finding it needs there.";

// The first words of a helper with no agent: what it is, which tools it has,
// and that its last message is the whole answer.
const ROLE =
  "You are a helper. Do the job below with the read, find and grep tools. " +
  ANSWER;

// The tools a helper with no agent may use, whatever the run it starts from has.
const TOOLS = "read,find,grep";

// The most agents the tool text lists, so a large folder does not cost every
// turn of the run.
const LISTED = 16;

// The most characters of one agent's description the tool text shows.
const SHOWN = 120;

// The tool text when the config folder has no agents.
const PLAIN =
  "Hands a self-contained job to a helper session that can only read files (read, find, grep) and returns its final answer. Use it for a search or a reading job whose details you do not need in your own context. The helper sees none of this conversation, so put everything it needs in prompt.";

// The opening of the tool text when the config folder has agents.
const WITH_AGENTS =
  "Hands a self-contained job to a helper session and returns its final answer. With no agent, the helper can only read files (read, find, grep). Use it for a job whose details you do not need in your own context. The helper sees none of this conversation, so put everything it needs in prompt.";

// A reason a person reads, from a rejection.
function said(error) {
  if (error && typeof error.message === "string") return error.message;
  return String(error);
}

// The env value of a variable the manifest lets this plugin read, trimmed, or
// an empty string.
function named(name) {
  const value = process.env[name];
  return typeof value === "string" ? value.trim() : "";
}

// The tool text that lists the agents, at most `LISTED` of them.
function described(agents) {
  const lines = [...agents.values()].slice(0, LISTED).map((agent) => {
    const text = agent.description.length > SHOWN
      ? `${agent.description.slice(0, SHOWN - 3)}...`
      : agent.description;
    return `- ${agent.name}: ${text}`;
  });
  if (agents.size > LISTED) lines.push(`- and ${agents.size - LISTED} more`);
  return `${WITH_AGENTS}\n\nAgents:\n${lines.join("\n")}`;
}

export default function (reagent) {
  const dir = typeof reagent.plugin.configDir === "string"
    ? `${reagent.plugin.configDir}/agents`
    : "";
  const { agents, broken } = dir === "" ? { agents: new Map(), broken: new Map() } : load(dir);
  const properties = {
    prompt: {
      type: "string",
      description:
        "The whole job: what to find or read, and what the answer must contain.",
    },
  };
  if (agents.size > 0 || broken.size > 0) {
    properties.agent = {
      type: "string",
      description:
        "The agent that does the job, from the list. Leave it out for the read-only helper.",
    };
  }

  // The start of a helper for `agent`, or the reason there is none.
  function helper(agent, prompt) {
    if (agent === "") {
      return { spec: { task: `${ROLE}\n\n${prompt}`, tools: TOOLS } };
    }
    if (broken.has(agent)) {
      return { error: `agent ${agent} cannot be used: ${broken.get(agent)}` };
    }
    const profile = agents.get(agent);
    if (profile === undefined) {
      const names = [...agents.keys()].sort();
      const known = names.length > 0
        ? `the agents are ${names.join(", ")}`
        : `${dir || "the config folder"} has no usable agent`;
      return { error: `no agent ${agent}: ${known}` };
    }
    const spec = {
      task: `${profile.role}\n\n${ANSWER}\n\n${prompt}`,
      tools: profile.tools,
    };
    if (profile.provider !== undefined) spec.provider = profile.provider;
    if (profile.model !== undefined) spec.model = profile.model;
    if (profile.permissions !== undefined) spec.permissions = profile.permissions;
    return { spec };
  }

  reagent.registerTool({
    name: "task",
    description: agents.size > 0 ? described(agents) : PLAIN,
    parameters: {
      type: "object",
      properties,
      required: ["prompt"],
    },
    timeoutMs: 1800000,
    run: async (args, context) => {
      const prompt = typeof args.prompt === "string" ? args.prompt.trim() : "";
      if (prompt === "") {
        return { text: "task needs a prompt", isError: true };
      }
      const agent = typeof args.agent === "string" ? args.agent.trim() : "";
      const { spec, error } = helper(agent, prompt);
      if (error !== undefined) return { text: error, isError: true };
      // The two variables say which provider and model a helper runs on when
      // its agent names none, so a run on a scripted provider can give its
      // helpers another one.
      const provider = named("REAGENT_TASK_PROVIDER");
      const model = named("REAGENT_TASK_MODEL");
      if (provider !== "" && spec.provider === undefined) spec.provider = provider;
      if (model !== "" && spec.model === undefined) spec.model = model;
      let id;
      try {
        id = await reagent.sessions.start(spec);
      } catch (error) {
        return {
          text: `task could not start a helper: ${said(error)}`,
          isError: true,
        };
      }
      // A cancel of this call stops the helper too, so a cancelled run leaves
      // no helper of its own behind.
      context.onCancel(() => reagent.sessions.cancel(id));
      const { reason, text } = await reagent.sessions.result(id);
      if (reason === "end_turn") {
        if (typeof text === "string" && text.trim() !== "") return text;
        return { text: "the helper gave no answer", isError: true };
      }
      const stop = `the helper stopped (${reason})`;
      const failed = reason === "error" || reason === "cancelled";
      if (typeof text === "string" && text !== "") {
        return { text: `${stop}:\n${text}`, isError: failed };
      }
      return { text: stop, isError: failed };
    },
  });
}
