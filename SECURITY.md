# Security policy

## Supported versions

Security fixes go to `master` and into the next release of the app. Older versions are not patched, so update to get a fix.

## Reporting a vulnerability

Do not open a public issue, pull request or discussion for a security problem. Report it through [GitHub private vulnerability reporting](https://github.com/cookieMonsterDev/kitchen/security/advisories/new) (**Security → Report a vulnerability**), with as much of this as you can:

- the app, and its version or commit
- how it runs: the Docker image or the plain program, and the operating system
- the configuration that matters, such as the storage or push provider, without secrets
- steps or a small script to reproduce the problem
- what an attacker can read, change or disrupt

## What happens next

The project has one maintainer, so handling is best effort. The aim is to:

1. acknowledge the report within 7 days;
2. confirm whether it is a vulnerability, and agree on a severity with you;
3. fix it, then publish a security advisory that credits you, unless you prefer to stay anonymous.

Please keep the details private until the advisory is published.

## Scope

In scope is the code of this repository, including the Docker images it builds.

Out of scope are:

- vulnerabilities in a dependency that the apps do not expose; report those to its maintainers
- vulnerabilities of a storage or push provider
- what the documentation already names as a limit, such as [providers without create-only uploads](https://cookiemonsterdev.github.io/kitchen/docs/sous-files/guides/storage/#without-create-only-uploads)
