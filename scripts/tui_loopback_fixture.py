"""One bounded, credential-free local provider fixture for the native TUI smoke."""

from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import socket
import threading


_REQUEST_SECONDS = 5


class OllamaFixture(HTTPServer):
    def __init__(self, replies, *, port=0, terminal_usage=None, literal_goal=None):
        super().__init__(("127.0.0.1", port), _OllamaHandler)
        self.terminal_usage = terminal_usage
        self.literal_goal = literal_goal
        self.timeout = _REQUEST_SECONDS
        self.replies = iter(replies)
        self.request_count = 0

    @property
    def endpoint(self):
        return f"http://127.0.0.1:{self.server_port}"

    def step(self, expected_requests):
        self.handle_request()
        if self.request_count != expected_requests:
            raise RuntimeError("the CLI did not make the expected fixture request")

    def process_request(self, request, client_address):
        # An inactivity timeout does not limit the entire exchange. Close the
        # accepted connection at the deadline so the synchronous step returns.
        deadline = threading.Timer(_REQUEST_SECONDS, _disconnect, args=(request,))
        deadline.start()
        try:
            super().process_request(request, client_address)
        finally:
            deadline.cancel()
            deadline.join()


def _disconnect(request):
    try:
        request.shutdown(socket.SHUT_RDWR)
    except OSError:
        # The handler may have already closed the connection.
        pass


class _OllamaHandler(BaseHTTPRequestHandler):
    # Also bound header parsing, which runs before do_POST.
    timeout = _REQUEST_SECONDS

    def log_message(self, *_):
        pass

    def do_POST(self):
        try:
            length = int(self.headers.get("Content-Length", "0"))
            if not 0 < length <= 64 * 1024:
                raise ValueError("unexpected request size")
            request = json.loads(self.rfile.read(length))
            if (
                self.path != "/api/chat"
                or self.headers.get("Authorization") is not None
                or request["model"] != "fixture-model"
                or request["stream"] is not False
            ):
                raise ValueError("unexpected local fixture request")
            if self.server.literal_goal is not None and not any(
                item.get("role") == "user"
                and self.server.literal_goal in (item.get("content") or "")
                for item in request.get("messages", ())
            ):
                raise ValueError("unexpected literal goal")
            reply = next(self.server.replies)
        except (ValueError, KeyError, TypeError, StopIteration, TimeoutError):
            self.send_error(400, "unexpected local fixture request")
            return
        if reply is None:
            self.send_error(503, "SYNTHETIC_ONLY-provider-unavailable")
            self.server.request_count += 1
            return
        name, arguments = reply
        response = {
            "message": {
                "role": "assistant",
                "tool_calls": [{"function": {"name": name, "arguments": arguments}}],
            }
        }
        if self.server.terminal_usage is not None:
            prompt, output = self.server.terminal_usage
            response.update(done=True, prompt_eval_count=prompt, eval_count=output)
        body = json.dumps(response).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        self.server.request_count += 1
