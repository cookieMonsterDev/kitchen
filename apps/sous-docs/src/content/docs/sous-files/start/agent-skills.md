---
title: Agent skills
description: Teach a coding agent to use sous-files in your app, or to run it.
order: 3
---

The repository has skills that teach coding agents, such as Claude Code, to work with sous-files:

| Skill | What it teaches |
| --- | --- |
| [`sous-files`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-files/skills/sous-files/SKILL.md) | The rules for every task, and which skill to read next |
| [`sous-files-uploads`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-files/skills/sous-files-uploads/SKILL.md) | Request, download, cancel and delete uploads, and receive and verify webhooks |
| [`sous-files-recipes`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-files/skills/sous-files-recipes/SKILL.md) | Thumbnails, conversion, HLS and file dimensions |
| [`sous-files-hosting`](https://github.com/cookieMonsterDev/kitchen/blob/master/apps/sous-files/skills/sous-files-hosting/SKILL.md) | Docker, buckets and several nodes |

## Install them

Copy the folders into the skills of your agent. For Claude Code, from the root of your project:

```sh
git clone --depth 1 https://github.com/cookieMonsterDev/kitchen.git /tmp/kitchen
mkdir -p .claude/skills
cp -R /tmp/kitchen/apps/sous-files/skills/* .claude/skills/
```

Copy them again after an update of sous-files.

## Read these docs as Markdown

Each page has a Markdown version at its address followed by `index.md`, which the button **Copy page** copies. [`llms.txt`](https://cookiemonsterdev.github.io/kitchen/llms.txt) lists them all.
