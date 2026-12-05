"""Feed the test WAV through the Python app (reference implementation).

Starts the app in-process with mic capture disabled (the WAV replaces
the microphone, mirroring scripts/phase3_e2e_test.py) and feeds the
WAV's PCM16 frames into the audio queue at real-time pace. Word events
are captured by ws_recorder.py, the same way as for the Rust run.

Usage:
    python run_python.py <config_path> <wav_path>
"""

import asyncio
import sys
from pathlib import Path

sys.path.insert(0, "/home/matteo/logos")

import soundfile as sf
import uvicorn

from core.config import load_config
from core.server import Core, create_app


async def _noop() -> None:
    pass


async def main(config_path: str, wav_path: str) -> None:
    config = load_config(Path(config_path))
    core = Core(config)
    # Disable live mic capture: the WAV replaces the microphone.
    core.audio.start = lambda: _noop()
    app = create_app(core)

    server = uvicorn.Server(uvicorn.Config(
        app,
        host=config["overlay"]["host"],
        port=config["overlay"]["port"],
        log_level="warning",
    ))
    server_task = asyncio.create_task(server.serve())
    # Wait for the lifespan (model load) to finish and the socket to bind.
    for _ in range(240):
        try:
            reader, writer = await asyncio.open_connection(
                config["overlay"]["host"], config["overlay"]["port"]
            )
            writer.close()
            break
        except OSError:
            await asyncio.sleep(0.5)

    samples, rate = sf.read(wav_path, dtype="int16")
    if samples.ndim > 1:
        samples = samples[:, 0]
    data = samples.tobytes()
    chunk = 5120  # 160 ms frames at 16 kHz
    offset = 0
    while offset < len(data):
        await core.audio.queue.put(data[offset:offset + chunk])
        offset += chunk
        await asyncio.sleep(chunk / 2 / rate)  # real-time pace
    # Let endpointing finalize the utterance.
    await asyncio.sleep(3.0)

    server.should_exit = True
    await server_task
    print("python app run complete", flush=True)


if __name__ == "__main__":
    asyncio.run(main(sys.argv[1], sys.argv[2]))