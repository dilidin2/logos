"""Record word events from a logos /ws endpoint to a JSONL file.

Connects with retries (the app may still be starting), records every
`word` event, and exits when the connection closes (app shutdown) or
the overall timeout expires. Used identically for the Python and the
Rust runs so both word streams are captured the same way.
"""

import asyncio
import json
import sys

import websockets


async def main(port: int, out_path: str, timeout_s: float = 600.0) -> None:
    url = f"ws://127.0.0.1:{port}/ws"
    ws = None
    while True:
        try:
            ws = await websockets.connect(url)
            break
        except OSError:
            await asyncio.sleep(0.5)
    print(f"recorder connected to {url}", flush=True)

    events = []

    async def consume():
        async for raw in ws:
            event = json.loads(raw)
            if event.get("type") == "word":
                events.append(event)
                with open(out_path, "a") as f:
                    f.write(json.dumps(event) + "\n")

    task = asyncio.create_task(consume())
    try:
        await asyncio.wait_for(task, timeout=timeout_s)
    except asyncio.TimeoutError:
        task.cancel()
    except websockets.exceptions.ConnectionClosed:
        # The app shut down and closed the socket: expected end of run.
        pass
    print(f"recorded {len(events)} word events -> {out_path}", flush=True)


if __name__ == "__main__":
    asyncio.run(main(int(sys.argv[1]), sys.argv[2]))