The nightly workflow failed.

**Run:** {{RUN_URL}}

| Job | What a failure means |
| --- | --- |
| 🛡️ Advisories | A vulnerability was published against a dependency we ship. **Triage first**: it affects released versions. Fix with an upgrade, or record a reasoned ignore in `deny.toml`. |
| 🪟 Windows build | Something stopped compiling on Windows, usually a Unix-only API. |
| 📈 Latest dependencies | A new upstream release breaks us. Not urgent, but now is the cheapest time to fix it. |
| 🔗 Links | A documentation link rotted. |

Later failures are added here as comments. Close this issue once the run is green again.
