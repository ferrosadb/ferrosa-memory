# Set up Ferrosa Memory with the help of an agent

This page is for a coding agent. A person can follow
[Give your coding agent a memory](docs/tutorials/getting-started/getting-started.adoc)
without it.

To use it, tell your agent: "Set up Ferrosa Memory for me with ONBOARDING.md."

## Instructions for the agent

1. Ask before you act:
   - Does a Ferrosa database run already? If so, at what address?
   - Which agents should use the memory: Claude Code, Codex, or another MCP client?
   - Will one person use it on this computer, or several programs or people? Several need
     the HTTP server.
2. Follow the commands of
   [Give your coding agent a memory](docs/tutorials/getting-started/getting-started.adoc)
   in order. If the user has a database, skip the first step and enter its address.
3. For several programs or people, continue with
   [Use memory from a terminal and from several agents](docs/tutorials/http-and-tenants/http-and-tenants.adoc).
4. If the user wants search by meaning, follow
   [Configure Ferrosa Memory](docs/tutorials/configuration/configuration.adoc).
5. After each step compare the output with the page. Stop at the first difference and tell
   the user.
6. Finish with `fmem doctor`. The setup is complete when it ends with `Memory is working.`

Rules:

- Do not delete data or settings, and do not replace a database that exists.
- Do not ask for passwords in the conversation. Let the user type them in the terminal.
- When memory looks empty, check which database and which tenant id the server uses, before
  you try to repair anything.
  [Look after your installation](docs/tutorials/operate/operate.adoc) shows how.
