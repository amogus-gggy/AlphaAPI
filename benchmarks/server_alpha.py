"""Benchmark server implemented with AlphaAPI."""
from __future__ import annotations

import asyncio
import os

from alphaapi import Application, JsonResponse, path


def json_endpoint(request):
    return JsonResponse({"message": "Hello, World!", "number": 42, "ok": True})


async def async_json_endpoint(request):
    return json_endpoint(request)


async def async_yield_endpoint(request):
    await asyncio.sleep(0)
    return json_endpoint(request)


cached_response = json_endpoint(None)


def cached_json_endpoint(request):
    return cached_response


def plaintext_endpoint(request):
    return "Hello, World!"


def item_endpoint(request, item_id: int):
    return JsonResponse({"item_id": item_id, "name": f"item-{item_id}"})


urlpatterns = [
    path("/json", json_endpoint),
    path("/async-json", async_json_endpoint),
    path("/async-yield", async_yield_endpoint),
    path("/cached-json", cached_json_endpoint),
    path("/plaintext", plaintext_endpoint),
    path("/items/<int:item_id>", item_endpoint),
]

app = Application(
    urlpatterns=urlpatterns,
    settings_config={"HTTP2_ENABLED": os.environ.get("ALPHAAPI_BENCH_HTTP1") != "1"},
)


if __name__ == "__main__":
    app.run(
        host="127.0.0.1",
        port=int(os.environ.get("PORT", "8000")),
        workers=int(os.environ["WORKERS"]) if os.environ.get("WORKERS") else None,
        access_log=False,
        event_loop=os.environ.get("ALPHAAPI_BENCH_LOOP"),
    )
