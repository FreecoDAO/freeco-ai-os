"""Run the REST client examples against a stub daemon.

The stub answers the way the real daemon does: spawning an agent replies
with ``agent_id`` (``SpawnResponse`` in crates/freeco-api/src/types.rs),
while listing agents replies with ``id``. An example that reads the wrong
field fails here with a KeyError instead of in front of a user.

Run with: python -I -m unittest discover -s sdk/python/tests
"""

import contextlib
import io
import json
import os
import re
import runpy
import sys
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SDK_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXAMPLES = os.path.join(SDK_DIR, "examples")
JS_DIR = os.path.join(os.path.dirname(SDK_DIR), "javascript")
if SDK_DIR not in sys.path:
    sys.path.insert(0, SDK_DIR)

import freeco_ai_client  # noqa: E402

AGENT_ID = "8a3c1f7e-0000-4000-8000-000000000001"
DEFAULT_URL = "http://localhost:4200"


class _StubDaemon(BaseHTTPRequestHandler):
    agents = {}

    def log_message(self, *args):
        pass

    def _json(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _read_body(self):
        length = int(self.headers.get("Content-Length") or 0)
        return json.loads(self.rfile.read(length) or b"{}")

    def _known(self, agent_id):
        if agent_id in self.agents:
            return True
        self._json(404, {"error": "Agent not found"})
        return False

    def do_GET(self):
        if self.path == "/api/health":
            self._json(200, {"status": "ok"})
        elif self.path == "/api/agents":
            self._json(200, [{"id": a, "name": n} for a, n in self.agents.items()])
        else:
            self._json(404, {"error": "not found"})

    def do_POST(self):
        body = self._read_body()
        if self.path == "/api/agents":
            self.agents[AGENT_ID] = body.get("template", "agent")
            self._json(
                201,
                {"agent_id": AGENT_ID, "name": self.agents[AGENT_ID], "security_review": ""},
            )
            return
        m = re.fullmatch(r"/api/agents/([^/]+)/message(/stream)?", self.path)
        if not m or not self._known(m.group(1)):
            if not m:
                self._json(404, {"error": "not found"})
            return
        if m.group(2):
            events = [{"type": "text_delta", "delta": "Once"}, {"type": "done"}]
            payload = "".join(f"data: {json.dumps(e)}\n\n" for e in events)
            payload += "data: [DONE]\n\n"
            data = payload.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        else:
            self._json(200, {"response": "hello"})

    def do_DELETE(self):
        m = re.fullmatch(r"/api/agents/([^/]+)", self.path)
        if not m:
            self._json(404, {"error": "not found"})
            return
        if self._known(m.group(1)):
            del self.agents[m.group(1)]
            self._json(200, {"status": "killed", "agent_id": m.group(1)})


class ExampleTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), _StubDaemon)
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()
        cls.stub_url = f"http://127.0.0.1:{cls.server.server_address[1]}"

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()

    def setUp(self):
        _StubDaemon.agents = {}
        self.seen_urls = []
        real_init = freeco_ai_client.Freeco.__init__
        test = self

        def redirected_init(client, base_url, headers=None):
            test.seen_urls.append(base_url)
            real_init(client, test.stub_url, headers)

        freeco_ai_client.Freeco.__init__ = redirected_init
        self.addCleanup(setattr, freeco_ai_client.Freeco, "__init__", real_init)

    def _run(self, name):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            runpy.run_path(os.path.join(EXAMPLES, name), run_name="__main__")
        return out.getvalue()

    def test_basic_example_uses_spawn_agent_id(self):
        out = self._run("client_basic.py")
        self.assertIn(f"Created agent: {AGENT_ID}", out)
        self.assertIn("Agent deleted.", out)
        self.assertEqual(_StubDaemon.agents, {}, "the example must delete the agent it made")
        self.assertEqual(self.seen_urls, [DEFAULT_URL])

    def test_streaming_example_uses_spawn_agent_id(self):
        out = self._run("client_streaming.py")
        self.assertIn(f"Agent: {AGENT_ID}", out)
        self.assertIn("Once", out)
        self.assertEqual(_StubDaemon.agents, {})
        self.assertEqual(self.seen_urls, [DEFAULT_URL])


class SourceTests(unittest.TestCase):
    """Static checks for the files that cannot run without a JS runtime."""

    FILES = [
        os.path.join(SDK_DIR, "freeco_ai_client.py"),
        os.path.join(SDK_DIR, "README.md"),
        os.path.join(EXAMPLES, "client_basic.py"),
        os.path.join(EXAMPLES, "client_streaming.py"),
        os.path.join(JS_DIR, "index.js"),
        os.path.join(JS_DIR, "index.d.ts"),
        os.path.join(JS_DIR, "examples", "basic.js"),
        os.path.join(JS_DIR, "examples", "streaming.js"),
    ]

    def test_no_old_port(self):
        for path in self.FILES:
            with open(path, encoding="utf-8") as f:
                self.assertNotRegex(f.read(), r"localhost:3000|127\.0\.0\.1:3000", path)

    def test_created_agent_read_as_agent_id(self):
        for path in self.FILES:
            with open(path, encoding="utf-8") as f:
                text = f.read()
            self.assertNotRegex(text, r"agent\[['\"]id['\"]\]|\bagent\.id\b", path)

    def test_package_json_links(self):
        with open(os.path.join(JS_DIR, "package.json"), encoding="utf-8") as f:
            pkg = json.load(f)
        repo = "https://github.com/FreecoDAO/freeco-ai-os"
        self.assertEqual(pkg["repository"]["url"], repo)
        self.assertTrue(pkg["homepage"].startswith(repo))
        self.assertEqual(pkg["bugs"]["url"], repo + "/issues")


if __name__ == "__main__":
    unittest.main()
