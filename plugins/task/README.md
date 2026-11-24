# reagent-task

A plugin that gives the model one tool, `task`.
`task` hands a self-contained job to a helper session and answers what that helper said.
With no agent, the helper can only read: it has the `read`, `find` and `grep` tools, and no other one.
An agent profile gives the helper its own role, tools, model and permission rules.
The helper sees none of the conversation that asked, so the prompt of the call must hold the whole job.
A `task` call returns the last message of the helper, so a helper puts every finding it needs to report there.

## Install

Copy the folder into the `plugins` folder of the config, or link it there:

```sh
cp -r plugins/task ~/.config/reagent/plugins/task
ln -s "$PWD/plugins/task" ~/.config/reagent/plugins/task
```

The folder is `<config>/plugins/<folder>/package.json`, where `<config>` is the config folder of reagent.
That folder is `$XDG_CONFIG_HOME/reagent`, or `~/.config/reagent` when `XDG_CONFIG_HOME` is not set.
A link of the whole folder works, because the plugin folder itself is resolved before it loads.
A link at a file inside the folder does not work, because the entry must stay inside the plugin folder.
A run says `entry <name> leaves the plugin folder` for an entry that does not.

## Agent profiles

An agent profile is one file, `<config>/agents/<name>.md`.
The plugin reads only that folder, never a folder of the project or of another tool.
It reads the profiles once, when the run loads it, so a change to a profile takes effect at the next run.

```markdown
---
name: implementer
description: Makes a planned change and runs the tests.
tools: read, find, grep, edit, write, bash
model: inherit
permissions:
  allow: ["Bash(cargo test:*)", "Bash(cargo nextest:*)"]
  deny: ["Bash(git push:*)"]
  default: deny
---
You make the change the job describes, then run the tests and report what they said.
```

The file starts with a front matter block between two `---` lines, and the role prompt follows it.

| Key | Required | Meaning |
|---|---|---|
| `name` | no | the name of the agent, which must match the file name when set |
| `description` | yes | one line the model reads to pick the agent |
| `tools` | yes | the tools the helper has, as a comma list or a `[a, b]` list of reagent tool names |
| `model` | no | the model the helper starts on, or `inherit` for the model of the run |
| `provider` | no | the provider the helper starts on, as `--provider` names it |
| `permissions` | no | rules the helper adds to the rules of the run: `allow`, `ask`, `deny` and `default`, as in `[permissions]` of `config.toml` |

A list is `[a, "b"]` on one line, or one `- item` line for each item below the key.
A key that is not in the table is an error.

The model passes an agent's name as the `agent` argument of `task`.
The role prompt opens the helper's task, then a line that says its last message is the whole answer, then the prompt of the call.
The tool text lists each agent with its description, 16 at most, so each profile costs tokens on every turn of a run.
With no profile, the tool text and the arguments of `task` stay as they are without agents.

A name with no profile is an error result that lists the names there are.
A profile file that is wrong is an error result that names the file and the reason, when a call asks for that agent, and the other profiles still work.

### Permissions

A helper with write tools works in the folder of the run that asked, and that run waits while it works, so two agents never edit at once.
A helper has no person to ask, so a call that its rules send to a person is refused.
Give a writing agent `default: deny` and an `allow` rule for each command it must run.
A deny rule wins over an ask rule and an ask rule wins over an allow rule, whatever file each comes from, so a profile cannot pass a rule of `config.toml` that asks or denies.
An approval saved for the project still allows its call in the helper, and only a deny rule stops that call.
The helper takes its sandbox from the config, as the run does.
See [plugin sessions](../../docs/plugin-sessions.md) for the `permissions` of a session start.

## The two variables

The helper runs on the provider, the model and the folder of the run that asked, unless an agent or a variable says otherwise.
The plugin reads two variables, which its `package.json` lists under `permissions.env`.

| Variable | Meaning |
|---|---|
| `REAGENT_TASK_PROVIDER` | the provider a helper starts on, as `--provider` names it, such as `fake:replies.json` |
| `REAGENT_TASK_MODEL` | the model a helper starts on |

A variable that is unset or empty keeps what the run uses.
The `provider` and `model` of an agent win over the variables.

## Limits

A run starts one helper at a time: the plugin thread serves one `task` call at a time, so a second call waits for the first to answer.
A helper cannot start helpers of its own, because a session at depth one starts no session.
A `task` call waits 30 minutes at most for its helper.
Esc stops the helper: a cancel of the run cancels the call, and the call cancels the session it started.
