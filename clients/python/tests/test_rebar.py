"""Tests for the Rebar Python client."""

import gc
import threading
import time
import weakref

import pytest
from rebar import Actor, Context, NotFoundError, Pid, Runtime, SendError


class TestRuntime:
    def test_create_and_close(self):
        rt = Runtime(node_id=1)
        rt.close()

    def test_context_manager(self):
        with Runtime(node_id=1) as rt:
            pass  # should not raise

    def test_close_idempotent(self):
        rt = Runtime(node_id=1)
        rt.close()
        rt.close()  # should not raise


class TestPid:
    def test_fields(self):
        pid = Pid(node_id=7, local_id=42)
        assert pid.node_id == 7
        assert pid.local_id == 42

    def test_str(self):
        pid = Pid(node_id=1, local_id=5)
        assert str(pid) == "<1.5>"

    def test_frozen(self):
        pid = Pid(node_id=1, local_id=1)
        with pytest.raises(AttributeError):
            pid.node_id = 2  # type: ignore


class TestSend:
    def test_send_invalid_pid(self):
        with Runtime(node_id=1) as rt:
            with pytest.raises(SendError):
                rt.send(Pid(node_id=1, local_id=999999), b"nope")


class TestRegistry:
    def test_register_and_whereis(self):
        with Runtime(node_id=1) as rt:
            pid = Pid(node_id=1, local_id=42)
            rt.register("test_service", pid)
            found = rt.whereis("test_service")
            assert found.node_id == 1
            assert found.local_id == 42

    def test_whereis_not_found(self):
        with Runtime(node_id=1) as rt:
            with pytest.raises(NotFoundError):
                rt.whereis("nonexistent")


class EchoActor(Actor):
    def __init__(self):
        self.started = False

    def handle_message(self, ctx: Context, msg: bytes | None) -> None:
        self.started = True


class TestActor:
    def test_spawn_actor(self):
        with Runtime(node_id=1) as rt:
            actor = EchoActor()
            pid = rt.spawn_actor(actor)
            assert pid.node_id == 1
            assert pid.local_id > 0


class StartedActor(Actor):
    def __init__(self):
        self.started = threading.Event()

    def handle_message(self, ctx: Context, msg: bytes | None) -> None:
        self.started.set()


class TestActorLifetime:
    def test_started_actor_is_not_retained_by_the_runtime(self):
        with Runtime(node_id=1) as rt:
            first = StartedActor()
            ref = weakref.ref(first)
            rt.spawn_actor(first)
            assert first.started.wait(timeout=5)
            second = StartedActor()
            rt.spawn_actor(second)
            assert second.started.wait(timeout=5)
            del first
            deadline = time.monotonic() + 5
            while ref() is not None and time.monotonic() < deadline:
                gc.collect()
                time.sleep(0.01)
            assert ref() is None
