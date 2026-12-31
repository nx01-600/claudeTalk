"""Builds the wake-phrase corpus in OUT: 16 kHz mono streams as the mic would
give them, plus wake.csv (stream,start_s,end_s of every "Oye Claude").
Used by wake.rs `live_wake_bench`. Needs edge-tts, PyAV and numpy.
    python wake.py OUT"""
import asyncio, io, sys, wave
from pathlib import Path
import av, edge_tts
import numpy as np

SR = 16000
OUT = Path(sys.argv[1])
CACHE = OUT / "tts"
CACHE.mkdir(parents=True, exist_ok=True)
VOICES = """es-CO-GonzaloNeural es-CO-SalomeNeural es-MX-JorgeNeural es-MX-DaliaNeural es-US-AlonsoNeural
es-US-PalomaNeural es-AR-TomasNeural es-AR-ElenaNeural es-ES-AlvaroNeural es-ES-ElviraNeural es-CL-LorenzoNeural
es-CL-CatalinaNeural es-PE-AlexNeural es-PE-CamilaNeural es-VE-SebastianNeural es-VE-PaolaNeural es-EC-LuisNeural
es-EC-AndreaNeural es-CR-JuanNeural es-CR-MariaNeural es-UY-MateoNeural es-UY-ValentinaNeural es-CU-ManuelNeural
es-DO-RamonaNeural""".split()
TALK = [
    "Entonces ayer estuvimos jugando hasta tarde y la verdad es que nos fue bastante bien, ganamos casi todas las partidas.",
    "No sé si viste el mensaje que mandó Andrés, pero dice que mañana no puede y que mejor lo dejemos para el viernes.",
    "Lo que pasa es que el servidor está en la nube y cuando se cae la conexión toca volver a empezar desde el principio.",
    "Yo creo que lo mejor es comprar la tarjeta ahora, porque en enero van a subir los precios otra vez.",
    "Cuidado por la derecha, hay dos detrás de la puerta y otro arriba en la escalera, cúbreme mientras recargo.",
    "Le pregunté a Claude ayer por la tarde y me dijo que el problema era la configuración, no el programa.",
    "Oye, y al final qué pasó con el carro, lo pudiste arreglar o toca llevarlo al taller la próxima semana.",
    "Mi hermana llega el domingo, así que tengo que limpiar la casa y comprar algo de comida para todos.",
]
ORDER = ["revisa el último commit y dime qué cambió.", "abre el proyecto y corre las pruebas.", "arregla el error de la página de inicio."]


async def tts(voice, text, sem):
    f = CACHE / f"{voice}-{abs(hash_(text))}.mp3"
    if not f.exists():
        async with sem:
            for attempt in range(15):
                try:
                    data = b"".join([c["data"] async for c in edge_tts.Communicate(text, voice).stream() if c["type"] == "audio"])
                    f.write_bytes(data)
                    break
                except Exception as e:
                    print("retry", voice, e)
                    await asyncio.sleep(2 + attempt * 3)
    c = av.open(io.BytesIO(f.read_bytes()))
    r = av.AudioResampler(format="s16", layout="mono", rate=SR)
    pcm = [o.to_ndarray().reshape(-1) for fr in c.decode(audio=0) for o in r.resample(fr)]
    pcm += [o.to_ndarray().reshape(-1) for o in r.resample(None)]
    a = np.concatenate(pcm).astype(np.float32) / 32768
    loud = np.where(np.abs(a) > 0.01)[0]  # Edge pads with silence
    return a[loud[0]:loud[-1] + 1]


def hash_(s):
    import zlib
    return zlib.crc32(s.encode())


def level(a, rms=0.05):
    return a * (rms / np.sqrt(np.mean(a**2)))


async def main():
    sem = asyncio.Semaphore(4)
    n = len(VOICES)
    wake = await asyncio.gather(*[tts(v, "Oye Claude.", sem) for v in VOICES])
    order = await asyncio.gather(*[tts(v, "Oye Claude, " + ORDER[i % 3], sem) for i, v in enumerate(VOICES)])
    talk = await asyncio.gather(*[tts(v, TALK[i % 8], sem) for i, v in enumerate(VOICES)])
    talk2 = await asyncio.gather(*[tts(v, TALK[(i + 3) % 8], sem) for i, v in enumerate(VOICES)])
    rng = np.random.default_rng(1)
    gap = lambda s: np.zeros(int(s * SR), np.float32)
    marks = []

    def write(name, parts):
        """parts: arrays, or (array, wake_len_s) for one that starts with the phrase."""
        out, t = [], 0
        for p in parts:
            a, w = p if isinstance(p, tuple) else (p, None)
            if w is not None:
                marks.append(f"{name},{t / SR:.2f},{t / SR + w:.2f}")
            out.append(a)
            t += len(a)
        a = np.concatenate(out)
        a = np.clip(a + rng.normal(0, 0.0015, len(a)), -1, 1)
        with wave.open(str(OUT / f"{name}.wav"), "wb") as f:
            f.setparams((1, 2, SR, 0, "NONE", ""))
            f.writeframes((a * 32767).astype(np.int16).tobytes())
        print(name, f"{len(a) / SR:.0f}s")

    L = [len(w) / SR for w in wake]
    alone, order_, pause, run = [gap(3)], [gap(3)], [gap(3)], [gap(3)]
    for i in range(n):
        w, t = level(wake[i]), level(talk[i])
        alone += [(w, L[i]), gap(2)]
        order_ += [(level(order[i]), L[i]), gap(2)]
        pause += [t, gap(0.6), (w, L[i]), gap(1.5)]
        run += [t, gap(0.2), (w, L[i]), gap(0.1), level(talk2[i]), gap(1.0)]
    write("alone", alone)
    write("order", order_)
    write("after_pause", pause)
    write("mid_talk", run)
    # a voice call on the speakers, 12 dB below, never pausing
    bg = np.concatenate([level(x, 0.0125) for x in talk2 + talk])
    over = [gap(2)]
    for i in range(n):
        over += [gap(2.0), (level(wake[i]), L[i]), gap(1.5)]
    a = np.concatenate([p[0] if isinstance(p, tuple) else p for p in over])
    t = 0
    for p in over:
        if isinstance(p, tuple):
            marks.append(f"over_call,{t / SR:.2f},{t / SR + p[1]:.2f}")
            p = p[0]
        t += len(p)
    write("over_call", [a + np.resize(bg, len(a))])
    # nobody calls Claude: talk with 0.25 s between sentences
    write("talk", [gap(3)] + [x for t in talk + talk2 for x in (level(t), gap(0.25))])
    (OUT / "wake.csv").write_text("\n".join(marks) + "\n")


asyncio.run(main())
