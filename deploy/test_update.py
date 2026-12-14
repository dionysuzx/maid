import hashlib
from pathlib import Path
import subprocess
import tempfile
import unittest

from update import reconcile, recover, update


def pin(data):
    return f"{'a' * 40} {hashlib.sha256(data).hexdigest()}\n"


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.home = Path(directory.name)
        self.current = self.home / "current"
        self.starts = []

    def activate(self):
        data = self.current.read_bytes()
        self.starts.append(data)
        if data == b"broken":
            raise subprocess.CalledProcessError(1, "restart")

    def deploy(self, data, desired=None):
        def fetch(commit, target):
            self.assertEqual(commit, "a" * 40)
            target.write_bytes(data)
        reconcile(self.home, desired or pin(data), fetch, self.activate)

    def test_unchanged_pin_is_idle_and_rollback_uses_cached_binary(self):
        self.deploy(b"first")
        self.deploy(b"first")
        self.deploy(b"next")
        reconcile(self.home, pin(b"first"), self.fail, self.activate)
        self.assertEqual(self.starts, [b"first", b"next", b"first"])

    def test_rejects_malformed_pin_and_corrupt_download_before_restart(self):
        self.deploy(b"first")
        good = pin(b"next")
        for bad in (good[1:], "a" + good, good[:-2], good + "x", good):
            with self.assertRaises(ValueError):
                self.deploy(b"wrong", bad)
        self.assertEqual(self.starts, [b"first"])
        self.assertEqual(self.current.read_bytes(), b"first")

    def test_failed_start_restores_previous_binary(self):
        self.deploy(b"first")
        with self.assertRaises(subprocess.CalledProcessError):
            self.deploy(b"broken")
        self.assertEqual(self.current.read_bytes(), b"first")
        self.assertEqual(self.starts, [b"first", b"broken", b"first"])

    def test_interrupted_upgrade_recovers_offline_before_checking_pin(self):
        self.deploy(b"first")
        with self.assertRaises(KeyboardInterrupt):
            reconcile(self.home, pin(b"next"),
                      lambda _, target: target.write_bytes(b"next"),
                      self.interrupt)
        self.assertEqual(self.current.read_bytes(), b"next")
        recover(self.home, self.activate)
        recover(self.home, self.activate)
        self.assertEqual(self.current.read_bytes(), b"first")
        self.assertEqual(self.starts, [b"first", b"first"])

    def interrupt(self):
        raise KeyboardInterrupt

    def test_recovery_retries_when_the_rollback_restart_itself_failed(self):
        self.deploy(b"first")
        def unavailable():
            raise subprocess.CalledProcessError(1, "restart")

        with self.assertRaises(subprocess.CalledProcessError):
            reconcile(self.home, pin(b"next"),
                      lambda _, target: target.write_bytes(b"next"), unavailable)
        self.assertEqual(self.current.read_bytes(), b"first")
        recover(self.home, self.activate)
        recover(self.home, self.activate)
        self.assertEqual(self.starts, [b"first", b"first"])

    def test_new_pin_can_repair_an_unstartable_rollback(self):
        self.deploy(b"first")
        (self.home / "pending").touch()

        def start():
            if self.current.read_bytes() == b"first":
                raise subprocess.CalledProcessError(1, "restart")
            self.activate()

        update(self.home, lambda: pin(b"fixed"),
               lambda _, target: target.write_bytes(b"fixed"), start)
        self.assertEqual(self.starts, [b"first", b"fixed"])
        self.assertFalse((self.home / "pending").exists())
