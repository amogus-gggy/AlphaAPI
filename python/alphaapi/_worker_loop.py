"""Message loop loaded as standalone source in a Python worker."""
from __future__ import annotations

import asyncio
import inspect
import traceback
from functools import partial
from typing import Any


async def invoke(callback: Any, *args: Any) -> Any:
    result = callback(*args)
    return await result if inspect.isawaitable(result) else result


async def serve(inbox: Any, outbox: Any, start: Any, dispatch: Any, stop: Any) -> None:
    await invoke(start)
    outbox.send((-1, b"", ""))
    tasks: dict[int, asyncio.Task[None]] = {}

    async def handle(number: int, payload: bytes) -> None:
        try:
            result = await invoke(dispatch, payload)
            if not isinstance(result, bytes):
                raise TypeError("worker dispatch must return bytes")
        except BaseException:
            outbox.send((number, b"", traceback.format_exc()))
        else:
            outbox.send((number, result, ""))

    def finished(task: asyncio.Task[None], number: int) -> None:
        tasks.pop(number, None)
        if task.cancelled():
            outbox.send((number, b"", "Python worker operation cancelled"))

    try:
        while True:
            message = await asyncio.to_thread(inbox.get)
            if message is None:
                break
            number, payload = message
            if payload is None:
                task = tasks.get(number)
                if task is not None:
                    task.cancel()
                continue
            task = asyncio.create_task(handle(number, payload))
            tasks[number] = task
            task.add_done_callback(partial(finished, number=number))
    finally:
        active = tuple(tasks.values())
        for task in active:
            task.cancel()
        if active:
            await asyncio.gather(*active, return_exceptions=True)
        await invoke(stop)
