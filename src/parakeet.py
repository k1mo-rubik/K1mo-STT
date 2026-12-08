"""Persistent Parakeet recognizer. Each frame is independent 16 kHz mono PCM."""
import sys

# Relative model filenames work with native Windows libraries and Unicode
# profile paths. Do not import Python modules from the model directory.
if sys.path and sys.path[0] == "":
    del sys.path[0]

import json
import math
import os
import re
import struct
from array import array
from bisect import bisect_left, bisect_right


RATE = 16_000


def align(result, duration_ms, short):
    text = result.text.strip()
    if not text:
        return []
    tokens = result.tokens
    times = result.timestamps
    durations = getattr(result, "durations", ())
    whole = [[0, duration_ms, text]]
    if not times or len(times) != len(tokens) or not all(map(math.isfinite, times)):
        return whole
    starts = [min(duration_ms, max(0, round(t * 1000))) for t in times]
    if any(b < a for a, b in zip(starts, starts[1:])):
        return whole
    if len(durations) == len(times) and all(math.isfinite(d) and d >= 0 for d in durations):
        ends = [min(duration_ms, s + round(d * 1000)) for s, d in zip(starts, durations)]
    else:
        ends = starts[1:] + [duration_ms]

    # SentencePiece tokens carry leading spaces. Split only when their joined
    # text matches the actual recognition (byte fallback can differ).
    pieces = [token.replace("▁", " ") for token in tokens]
    joined = "".join(pieces)
    if joined.split() != text.split():
        return [[starts[0], max(starts[0], ends[-1]), text]]
    offsets = []
    chars = 0
    for token in pieces:
        chars += len(token)
        offsets.append(chars)
    segments = []
    for word in re.finditer(r"\S+", joined):
        start = starts[bisect_right(offsets, word.start())]
        end = ends[bisect_left(offsets, word.end())]
        value = word.group()
        if segments:
            begin, prev_end, phrase = segments[-1]
            if (not phrase.endswith((".", "?", "!", "…"))
                    and start - prev_end < (350 if short else 800)
                    and end - begin <= (2000 if short else 10000)
                    and len(phrase) + 1 + len(value) <= (32 if short else 140)):
                segments[-1] = [begin, max(prev_end, end), phrase + " " + value]
                continue
        segments.append([start, max(start, end), value])
    return segments


def load_cpu():
    try:
        import sherpa_onnx
    except (ImportError, OSError) as error:
        raise RuntimeError(
            "Не удалось загрузить sherpa-onnx. Проверьте Python и установите "
            f"sherpa-onnx из вкладки «Настройки». {error}"
        ) from error

    recognizer = sherpa_onnx.OfflineRecognizer.from_transducer(
        encoder="encoder.int8.onnx",
        decoder="decoder.int8.onnx",
        joiner="joiner.int8.onnx",
        tokens="tokens.txt",
        model_type="nemo_transducer",
        provider="cpu",
        num_threads=min(os.cpu_count() or 1, 4),
    )
    def decode(audio):
        stream = recognizer.create_stream()
        stream.accept_waveform(RATE, audio)
        recognizer.decode_stream(stream)
        return stream.result

    return decode


def read_exact(source, count):
    data = source.read(count)
    if len(data) != count:
        raise EOFError("Канал аудио закрыт до конца сообщения")
    return data


def decode_clip(decode, source, short):
    count, = struct.unpack("<I", read_exact(source, 4))
    if not 0 < count <= RATE * 20:
        raise ValueError("Некорректная длина аудиофрагмента")
    audio = array("f")
    audio.frombytes(read_exact(source, 4 * count))
    if sys.byteorder != "little":
        audio.byteswap()
    if not any(abs(v) >= 0.0001 for v in audio):
        return []
    if count < RATE // 2:
        audio.extend(array("f", [0.0]) * (RATE // 2 - count))
    return align(decode(audio), count * 1000 // RATE, short)


def run(send):
    source = sys.stdin.buffer
    gpu_size = int(sys.argv[2])
    device = sys.argv[3]
    if device == "cpu":
        decode = load_cpu()
    else:
        # Imported from the application's embedded source, independent of cwd.
        import types
        module = types.ModuleType("k1mo_parakeet_gpu")
        sys.modules[module.__name__] = module
        exec(compile(read_exact(source, gpu_size), "parakeet_gpu.py", "exec"), module.__dict__)
        decode = module.create_gpu_recognizer(os.getcwd(), int(device)).decode
    send({"ready": device})

    # EOF while waiting here also handles loss of the parent process. Keep
    # model weights, but never pass previous audio, text or timing to a frame.
    while mode := source.read(1):
        if mode not in (b"N", b"S"):
            raise ValueError("Неизвестная команда Parakeet")
        send({"segments": decode_clip(decode, source, mode == b"S")})


def main():
    # Keep protocol on a dedicated duplicate. DLLs and Python packages that
    # print to stdout normally now share stderr with diagnostic messages.
    with os.fdopen(os.dup(sys.stdout.fileno()), "wb") as channel:
        sys.stdout.flush()
        os.dup2(sys.stderr.fileno(), sys.stdout.fileno())
        def send(message):
            payload = json.dumps(message, ensure_ascii=True, allow_nan=False).encode("ascii")
            channel.write(b"\x1eK1MO-PARAKEET-1 " + payload + b"\n")
            channel.flush()
        try:
            run(send)
        except Exception as error:
            send({"error": str(error)[:3000] or type(error).__name__})
            raise SystemExit(1) from None


if __name__ == "__main__":
    main()
