import json
from pathlib import Path
import tempfile
import threading
import unittest
import urllib.error
import urllib.request

from swarmhub.__main__ import initialize
from swarmhub.config import load
from swarmhub.controller import Controller
from swarmhub.server import Server


class BrainScopeTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        root = Path(self.temp.name)
        self.config = load(initialize(str(root / "state"))["config"], "controller")
        self.config["projects"] = {name: {"authorization": "Isolated scope fixture"} for name in ("allowed", "private")}
        self.config["default_project"] = "private"
        self.key = "scoped-brain-test-credential-12345678"
        key_path = root / "brain.key"
        key_path.write_text(self.key)
        key_path.chmod(0o600)
        self.config["brain_tokens"] = {"brain": {"token_file": str(key_path), "projects": ["allowed"],
                                                       "scopes": ["runs:create", "runs:read"]}}
        self.c = Controller(self.config)
        self.addCleanup(self.c.store.close)
        self.server = Server(("127.0.0.1", 0), self.c)
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = "http://127.0.0.1:" + str(self.server.server_port)

    def call(self, path, body=None):
        request = urllib.request.Request(self.url + "/api/v1/" + path,
            data=json.dumps(body).encode() if body is not None else None,
            headers={"Content-Type": "application/json", "Authorization": "Bearer " + self.key})
        with urllib.request.urlopen(request, timeout=3) as response:
            return json.load(response)

    def denied(self, path, body):
        with self.assertRaises(urllib.error.HTTPError) as error:
            self.call(path, body)
        self.assertEqual(error.exception.code, 403)
        error.exception.close()

    def test_card_requires_explicit_project_in_credential_scope(self):
        self.denied("cards", {"description": "Implicit private default"})
        self.denied("cards", {"project": "private", "description": "Explicit private"})
        card = self.call("cards", {"project": "allowed", "description": "Scoped task", "autopilot": False,
                                    "start_immediately": False,
                                    "_terminal_permissions": {"merge": True, "deploy": True}})
        self.assertEqual(card["project"], "allowed")
        self.assertEqual(card["terminal_permissions"], {"merge": False, "deploy": False})
        self.assertEqual(card["created_by"], "brain:brain")

    def test_create_or_enable_auto_cannot_escalate_to_publication(self):
        for policy in ({"auto_merge": True}, {"auto_deploy": True}):
            with self.subTest(policy=policy):
                self.config["projects"]["allowed"] = {"authorization": "Isolated", **policy}
                card = self.call("cards", {"project": "allowed", "description": "Manual scoped task",
                                            "autopilot": False, "start_immediately": False})
                self.denied("cards", {"project": "allowed", "description": "Automatic publication"})
                self.denied("cards/" + card["id"], {"autopilot": True})
                if policy.get("auto_deploy"):
                    self.denied("runs", {"project": "allowed", "idea": "Direct automatic publication", "idempotency_key": "deny"})
                self.denied("cards/" + card["id"] + "/move", {"lane": "done"})

    def test_board_and_snapshot_do_not_reveal_out_of_scope_projects(self):
        from swarmhub.board import get_board
        board = get_board(self.c)
        for project in ("private", "allowed"):
            board.create_card({"project": project, "description": project, "autopilot": False, "start_immediately": False})
        self.assertEqual([card["project"] for card in self.call("board")["cards"]], ["allowed"])
        self.assertEqual([project["id"] for project in self.call("snapshot")["projects"]], ["allowed"])
        self.denied("board?project=private", None)

    def test_scoped_brain_cannot_authorize_operator_recovery(self):
        self.denied("runs/run-fixture/retry", {"job_id": "job-fixture", "idempotency_key": "brain-retry"})
        self.denied("runs/run-fixture/reconcile-publication", {"job_id": "job-fixture", "pr_number": 7, "idempotency_key": "brain-reconcile"})

    def test_message_scope_cannot_create_work_or_publish_through_chat_intent(self):
        self.server.brain_tokens['brain']['scopes'] = ['runs:read', 'runs:message']
        run = self.c.submit({'project': 'allowed', 'idea': 'Scope fixture', 'idempotency_key': 'message-scope'})
        before = len(self.c.store.all('jobs'))
        for kind, text in (('auto', 'merge results'), ('merge', 'merge'), ('task', 'Add another change')):
            self.denied('runs/' + run['id'] + '/messages', {'text': text, 'kind': kind, 'idempotency_key': 'deny-' + kind})
        self.assertEqual(len(self.c.store.all('jobs')), before)
        answer = self.call('runs/' + run['id'] + '/messages', {'text': 'status', 'kind': 'question', 'idempotency_key': 'question-only'})
        self.assertEqual(answer['message']['source'], 'controller_evidence')

    def test_worker_publication_metadata_is_filtered_to_readable_repositories(self):
        self.config['projects']['allowed']['github_repo'] = 'owner/allowed'
        self.config['projects']['private']['github_repo'] = 'owner/private'
        self.c.register_worker({'id': 'publisher', 'machine': 'fixture', 'projects': ['allowed', 'private'],
            'harnesses': ['codex'], 'capabilities': ['github-pr-merge-v1'], 'publication_scopes': [
                {'repo': repo, 'branches': ['main'], 'policy': 'pull_request'} for repo in ('owner/allowed', 'owner/private')]}, 'publisher')
        snapshot = self.call('snapshot')
        self.assertEqual(snapshot['workers'][0]['projects'], ['allowed'])
        self.assertEqual([scope['repo'] for scope in snapshot['workers'][0]['publication_scopes']], ['owner/allowed'])


if __name__ == "__main__":
    unittest.main()
