---
title: Agent skills
description: Teach a coding agent to use sous-push in your app, or to run it.
order: 3
---

The repository has skills that teach coding agents, such as Claude Code, to work with sous-push:

| Skill | What it teaches |
| --- | --- |
| [`sous-push`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-push/skills/sous-push/SKILL.md) | The rules for every task, and which skill to read next |
| [`sous-push-sending`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-push/skills/sous-push-sending/SKILL.md) | Devices, sending, topics, segments, campaigns, rules, previews, stories and webhooks |
| [`sous-push-mobile`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-push/skills/sous-push-mobile/SKILL.md) | Client code for iOS, macOS, Android, Web, KaiOS, HarmonyOS, Linux, React Native and Flutter |
| [`sous-push-hosting`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-push/skills/sous-push-hosting/SKILL.md) | Configuration, providers, optional features, SQLite, PostgreSQL, Docker and telemetry |

## Install them

Copy the folders into the skills of your agent. For Claude Code, from the root of your project:

```sh
git clone --depth 1 https://github.com/cookieMonsterDev/kitchen.git /tmp/kitchen &&
  mkdir -p .claude/skills &&
  cp -R /tmp/kitchen/apps/sous-push/skills/* .claude/skills/ &&
  rm -rf /tmp/kitchen
```

Do it again after an update of sous-push.

## Read these docs as Markdown

Each page has a Markdown version at its address followed by `index.md`, which the button **Copy page** copies. [`llms.txt`](https://cookiemonsterdev.github.io/kitchen/llms.txt) lists them all.
