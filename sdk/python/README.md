# FreEco.ai Python SDK (optional)

Two small, dependency-free Python modules. **Nothing in FreEco.ai depends on
them**: the daemon, the dashboard, the CLI, skills and hands all work without
this package. Install it only if you write Python code that talks to FreEco.ai.

| Module | Use it for |
|---|---|
| `freeco_ai_client` | External Python programs that drive the daemon's REST API (create agents, send messages, stream replies). |
| `freeco_ai_sdk` | Agents written in Python that the kernel runs as a subprocess. It reads the request from stdin and writes the reply to stdout as JSON lines (`Agent`, `read_input`, `respond`, `log`). |

## Install

From a checkout of the repository:

```bash
pip install ./sdk/python
```

Requires Python 3.9 or newer.

## REST client

```python
from freeco_ai_client import Freeco

client = Freeco("http://127.0.0.1:4200")
agent = client.agents.create(template="assistant")
print(client.agents.message(agent["agent_id"], "Hello!"))
```

If the daemon has an API key set, pass it as a header:
`Freeco(url, headers={"Authorization": "Bearer <key>"})`.

## Python-subprocess agent

```python
from freeco_ai_sdk import Agent

agent = Agent()

@agent.on_message
def handle(message: str, context: dict) -> str:
    return f"You said: {message}"

agent.run()
```

More examples are in `examples/`.

## Licence

FreEco Ethical Licence 1.0, a modified Hippocratic License 3.0; see
`LICENSE.md` (a copy of the repository's root `LICENSE.md`).
