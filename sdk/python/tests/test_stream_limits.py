"""A saturated coordinator must still answer unary calls and recover disconnected slots."""
import asyncio

import grpc
import pytest

from conftest import Sandbox
from mascc._discovery import Address
from mascc.v1 import events_pb2, mascc_pb2 as pb
from mascc.v1.mascc_pb2_grpc import MasccStub


def test_watch_and_events_share_a_bounded_budget(sb: Sandbox) -> None:
    async def exercise(address: Address) -> None:
        # Separate HTTP/2 connections keep the transport's per-connection limit out of this test.
        channels = [grpc.aio.insecure_channel(address.target(), options=(
            ("grpc.use_local_subchannel_pool", 1), ("grpc.default_authority", "localhost")
        )) for _ in range(4)]
        try:
            stubs = [MasccStub(ch) for ch in channels]
            watches = [stubs[i % 4].Watch(pb.WatchRequest()) for i in range(256)]
            started = await asyncio.wait_for(asyncio.gather(*(w.read() for w in watches)), 60)
            assert all(m.HasField("created") for m in started)
            stub = stubs[0]
            assert (await stub.Status(pb.StatusRequest(), timeout=10)).watches == 256
            with pytest.raises(grpc.aio.AioRpcError) as exc:
                await stub.Events(events_pb2.EventsRequest(), timeout=10).read()
            assert exc.value.code() == grpc.StatusCode.RESOURCE_EXHAUSTED
            for stream in watches:
                stream.cancel()
            for _ in range(100):
                if not (await stub.Status(pb.StatusRequest(), timeout=10)).watches:
                    break
                await asyncio.sleep(0.05)
            else:
                pytest.fail("disconnected watches retained their slots")
            events = stub.Events(events_pb2.EventsRequest(), timeout=10)
            assert (await events.read()).HasField("started")
            events.cancel()
        finally:
            await asyncio.gather(*(ch.close() for ch in channels))

    server = sb.serve()
    addr = Address.unix(sb.socket)
    try:
        asyncio.run(exercise(addr))
    finally:
        addr.release()
        server.terminate()
        server.wait(timeout=10)
