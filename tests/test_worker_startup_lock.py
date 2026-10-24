"""Real OS locks fence replacement workers throughout bounded startup grace."""
import errno
import os
from pathlib import Path
import signal
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock, patch

from swarmhub.worker import Worker, WorkerError


class StartupLockTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.worker = Worker.__new__(Worker)
        self.worker.state = Path(self.temp.name)
        self.worker.stop = threading.Event()
        self.worker.config = {}
        self.worker._hub = None
        self.worker.register = Mock(side_effect=AssertionError("Must own lock before registration"))
        self.path = self.worker.state / ".worker-runtime.lock"
        self.path.write_bytes(b"original-owner-marker")

    def test_held_lock_released_briefly_then_waiter_acquires_same_file(self):
        owner = self.worker._lock_runtime(); released = threading.Event()
        original_inode = self.path.stat().st_ino
        def release():
            time.sleep(0.12); os.close(owner); released.set()
        thread = threading.Thread(target=release); thread.start()
        acquired = None
        try:
            start = time.monotonic(); acquired = self.worker._lock_runtime(wait_s=0.8)
            self.assertIsNotNone(acquired)
            self.assertGreaterEqual(time.monotonic() - start, 0.1)
            self.assertLess(time.monotonic() - start, 0.7)
            self.assertEqual(self.path.stat().st_ino, original_inode)
            os.lseek(acquired, 0, os.SEEK_SET)
            self.assertEqual(os.read(acquired, 1000), b"original-owner-marker")
        finally:
            thread.join(timeout=1)
            if acquired is not None: os.close(acquired)
            if not released.is_set(): os.close(owner)

    def test_held_past_deadline_fails_bounded_and_immediate_default_is_preserved(self):
        owner = self.worker._lock_runtime()
        try:
            start = time.monotonic()
            with self.assertRaises(WorkerError): self.worker._lock_runtime()
            self.assertLess(time.monotonic() - start, 0.1)
            start = time.monotonic()
            with self.assertRaises(WorkerError): self.worker._lock_runtime(wait_s=0.18)
            elapsed = time.monotonic() - start
            self.assertGreaterEqual(elapsed, 0.15)
            self.assertLess(elapsed, 0.6)
            os.lseek(owner, 0, os.SEEK_SET)
            self.assertEqual(os.read(owner, 1000), b"original-owner-marker")
        finally: os.close(owner)

    def test_stop_during_run_grace_prevents_registration_and_restores_signal_handlers(self):
        owner = self.worker._lock_runtime()
        prior = {sig: signal.getsignal(sig) for sig in (signal.SIGTERM, signal.SIGINT)}
        def cancel():
            time.sleep(0.12)
            self.assertFalse(self.worker.register.called)
            self.worker.stop.set()
        thread = threading.Thread(target=cancel); thread.start()
        try:
            start = time.monotonic(); self.worker.run(once=True)
            self.assertLess(time.monotonic() - start, 0.7)
            self.worker.register.assert_not_called()
            for sig, handler in prior.items(): self.assertEqual(signal.getsignal(sig), handler)
            self.worker.stop.clear()
            with self.assertRaises(WorkerError): self.worker._lock_runtime()
        finally:
            thread.join(timeout=1); os.close(owner)

    def test_explicit_stop_before_start_never_registers_or_opens_lock(self):
        self.path.unlink(); self.worker.stop.set()
        self.worker.run(once=True)
        self.worker.register.assert_not_called()
        self.assertFalse(self.path.exists())

    @unittest.skipIf(os.name == "nt", "POSIX error injection; real lock tests cover both platforms")
    def test_noncontention_error_is_not_retried(self):
        with patch("fcntl.flock", side_effect=PermissionError(errno.EPERM, "fixture denial")), \
             patch.object(self.worker.stop, "wait") as wait:
            with self.assertRaises(WorkerError) as error: self.worker._lock_runtime(wait_s=5)
        self.assertEqual(error.exception.reason, "permission_denied")
        wait.assert_not_called()


if __name__ == "__main__": unittest.main()
