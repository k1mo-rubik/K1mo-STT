"""Embedded by Rust: python -c CODE PCM_PATH TURNS_JSON MODELS_DIR."""

import hashlib
import http.client
import json
import os
import sys
import tempfile
import time
import urllib.error
import urllib.request
from array import array
from pathlib import Path


SAMPLE_RATE = 16_000
BLOCK_SIZE = 1024 * 1024
SEGMENTATION = (
    "pyannote-segmentation-3.0.onnx",
    "https://huggingface.co/csukuangfj/sherpa-onnx-pyannote-segmentation-3-0/"
    "resolve/9403a6902bb58e3d5ae8c7e77c3422de279db2e0/model.onnx",
    5_992_913,
    "220ad67ca923bef2fa91f2390c786097bf305bceb5e261d4af67b38e938e1079",
)
EMBEDDING = (
    "3dspeaker-eres2net-base.onnx",
    "https://huggingface.co/csukuangfj/speaker-embedding-models/"
    "resolve/a8055d6daef723a6a4ecf4de233708575bf4994f/"
    "3dspeaker_speech_eres2net_base_sv_zh-cn_3dspeaker_16k.onnx",
    39_593_762,
    "f1ee61be04000b50392a63442e5dd9feaea7e81dddd494d3647cf1c3d88a1498",
)


def verified(path, size, digest):
    try:
        if path.stat().st_size != size:
            return False
        with path.open("rb") as stream:
            checksum = hashlib.sha256()
            for block in iter(lambda: stream.read(BLOCK_SIZE), b""):
                checksum.update(block)
        return checksum.hexdigest() == digest
    except FileNotFoundError:
        return False


def download_model(url, partial, size):
    chunk_size = 4 * 1024 * 1024
    failures = 0
    with partial.open("r+b") as dest:
        while dest.tell() < size:
            start = dest.tell()
            end = min(start + chunk_size, size) - 1
            request = urllib.request.Request(
                f"{url}?download=true&offset={start}",
                headers={"Range": f"bytes={start}-{end}", "Accept-Encoding": "identity"},
            )
            try:
                with urllib.request.urlopen(request, timeout=30) as source:
                    if source.status == 206:
                        if source.headers.get("Content-Range") != f"bytes {start}-{end}/{size}":
                            raise ValueError("Сервер вернул некорректный диапазон данных.")
                        limit = end + 1
                    elif source.status == 200:
                        # A server may answer a range request with the entire object.
                        dest.seek(0)
                        dest.truncate()
                        limit = size
                    else:
                        raise OSError(f"HTTP {source.status}")
                    while block := source.read(256 * 1024):
                        if dest.tell() + len(block) > limit:
                            raise ValueError("Размер загруженных данных превышает ожидаемый.")
                        dest.write(block)
                    if dest.tell() != limit:
                        raise OSError("Соединение закрыто до окончания загрузки.")
            except (OSError, http.client.HTTPException) as error:
                if isinstance(error, urllib.error.HTTPError) and error.code not in (408, 429) and error.code < 500:
                    raise
                failures += 1
                if failures >= 4:
                    raise
                time.sleep(2 ** (failures - 1))


def model_file(directory, model):
    name, url, size, digest = model
    path = directory / name
    directory.mkdir(parents=True, exist_ok=True)
    if verified(path, size, digest):
        return str(path)

    with tempfile.NamedTemporaryFile(dir=os.environ.get("K1MO_DOWNLOAD_TEMP", directory), suffix=".part", delete=False) as tmp:
        partial = Path(tmp.name)
    try:
        try:
            download_model(url, partial, size)
        except (OSError, http.client.HTTPException) as exc:
            raise RuntimeError(f"Не удалось загрузить модель {name}: {exc}") from exc
        if not verified(partial, size, digest):
            raise ValueError(f"Загруженная модель {name} не прошла проверку SHA-256.")
        try:
            os.replace(partial, path)
        except PermissionError:
            # Another instance may already have installed and opened this file.
            if not verified(path, size, digest):
                raise
        return str(path)
    finally:
        partial.unlink(missing_ok=True)


def read_pcm(path):
    size = path.stat().st_size
    if size % 2:
        raise ValueError("Повреждён файл с 16-битными аудиоданными.")
    # The native diarizer accepts the sample count as a signed 32-bit integer.
    if size // 2 > 2**31 - 1:
        raise ValueError("Аудиофайл слишком длинный для разделения по говорящим.")
    waveform = array("f")
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(BLOCK_SIZE), b""):
            pcm = array("h")
            pcm.frombytes(block)
            if sys.byteorder != "little":
                pcm.byteswap()
            waveform.extend(sample / 32768.0 for sample in pcm)
    return waveform


def diarize(pcm_path, models_dir):
    try:
        import sherpa_onnx as sherpa
    except (ImportError, OSError) as exc:
        raise RuntimeError(
            "Для разделения по говорящим установите пакет в используемый Python: "
            "python -m pip install sherpa-onnx==2.0.3"
        ) from exc

    waveform = read_pcm(pcm_path)
    if not waveform:
        return []
    cache = models_dir / "diarization"
    threads = min(4, os.cpu_count() or 1)
    config = sherpa.OfflineSpeakerDiarizationConfig(
        segmentation=sherpa.OfflineSpeakerSegmentationModelConfig(
            pyannote=sherpa.OfflineSpeakerSegmentationPyannoteModelConfig(
                model=model_file(cache, SEGMENTATION)
            ),
            num_threads=threads,
            provider="cpu",
        ),
        embedding=sherpa.SpeakerEmbeddingExtractorConfig(
            model=model_file(cache, EMBEDDING), num_threads=threads, provider="cpu"
        ),
        clustering=sherpa.FastClusteringConfig(num_clusters=-1, threshold=0.5),
    )
    if not config.validate():
        raise ValueError("Некорректная конфигурация моделей разделения речи.")
    engine = sherpa.OfflineSpeakerDiarization(config)
    if engine.sample_rate != SAMPLE_RATE:
        raise ValueError("Частота модели не соответствует входному звуку 16 кГц.")
    duration_ms = round(len(waveform) * 1000 / SAMPLE_RATE)
    segments = sorted(
        engine.process(waveform).sort_by_start_time(),
        key=lambda s: (s.start, s.end, s.speaker),
    )
    speakers = {}
    turns = []
    for segment in segments:
        start = max(0, round(segment.start * 1000))
        end = min(duration_ms, round(segment.end * 1000))
        if start < end:
            speaker = speakers.setdefault(segment.speaker, len(speakers) + 1)
            turns.append({"start_ms": start, "end_ms": end, "speaker": speaker})
    return turns


def main():
    pcm, output, models = map(Path, sys.argv[1:])
    turns = diarize(pcm, models)
    with tempfile.NamedTemporaryFile(dir=output.parent, delete=False) as tmp:
        partial = Path(tmp.name)
    try:
        partial.write_text(json.dumps(turns, separators=(",", ":")), encoding="utf-8")
        os.replace(partial, output)
    finally:
        partial.unlink(missing_ok=True)


try:
    main()
except Exception as error:
    reason = "Недостаточно памяти." if isinstance(error, MemoryError) else str(error)
    sys.stderr.buffer.write(f"Разделение по говорящим: {reason}\n".encode("utf-8"))
    sys.exit(1)
