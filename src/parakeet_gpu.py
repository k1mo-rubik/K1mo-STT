"""DirectML encoder and CPU TDT search for the sherpa NeMo Parakeet v3 export."""

import json
import os
import tempfile
from pathlib import Path
from types import SimpleNamespace

import kaldi_native_fbank as knf
import numpy as np
import onnxruntime as ort


DML = "DmlExecutionProvider"
CPU = "CPUExecutionProvider"


def _options():
    options = ort.SessionOptions()
    options.execution_mode = ort.ExecutionMode.ORT_SEQUENTIAL
    options.enable_mem_pattern = False
    options.inter_op_num_threads = 1
    options.intra_op_num_threads = min(4, os.cpu_count() or 1)
    return options


def _encoder(model, device_id):
    if device_id < 0 or DML not in ort.get_available_providers():
        raise RuntimeError("Для выбранной видеокарты недоступен DirectML в ONNX Runtime.")
    # The Python constructor can recreate a failed session with the CPU provider.
    # A warm-up trace also detects graphs registered with DML but placed on CPU.
    with tempfile.TemporaryDirectory(prefix="k1mo-dml-", ignore_cleanup_errors=True) as temp:
        options = _options()
        options.enable_profiling = True
        options.profile_file_prefix = str(Path(temp) / "encoder")
        session = ort.InferenceSession(
            str(model), sess_options=options,
            providers=[(DML, {"device_id": str(device_id)}), CPU],
        )
        try:
            session.disable_fallback()
            if DML not in session.get_providers():
                raise RuntimeError(f"Не удалось открыть DirectML на адаптере {device_id}.")
            inputs = session.get_inputs()
            # The NeMo export accepts float32[B,128,T] and int64[B].
            session.run(None, {
                inputs[0].name: np.zeros((1, 128, 64), dtype=np.float32),
                inputs[1].name: np.array([64], dtype=np.int64),
            })
        finally:
            trace = session.end_profiling()
        with open(trace, encoding="utf-8") as stream:
            events = json.load(stream)
        # Exclude copies, shapes and other bookkeeping when deciding whether the
        # GPU actually computed part of the acoustic model.
        for event in events:
            args = event.get("args", {})
            if event.get("cat") != "Node" or args.get("provider") != DML:
                continue
            op = args.get("op_name", "").lower()
            if any(term in op for term in ("dmlfused", "matmul", "gemm", "conv", "attention")):
                return session
    raise RuntimeError(
        f"DirectML не выполняет вычислительные узлы энкодера на адаптере {device_id}."
    )


def _filterbank(normalize):
    # Match sherpa-onnx's NeMo transducer frontend (v2.0.3 features.h,
    # offline-stream.cc and OfflineRecognizerTransducerNeMoImpl::PostInit).
    opts = knf.FbankOptions()
    opts.frame_opts.dither = 0.0
    opts.frame_opts.snip_edges = False
    opts.frame_opts.remove_dc_offset = False
    opts.frame_opts.window_type = "povey"
    opts.mel_opts.low_freq = 0.0
    opts.mel_opts.high_freq = -400.0
    opts.mel_opts.num_bins = 128
    opts.mel_opts.is_librosa = True
    if normalize:
        opts.use_log_floor = False
        opts.eps = 2.0 ** -24
    return opts


class _Recognizer:
    def __init__(self, model_dir, device_id):
        self.encoder = _encoder(model_dir / "encoder.int8.onnx", device_id)
        self.decoder = ort.InferenceSession(
            str(model_dir / "decoder.int8.onnx"), sess_options=_options(), providers=[CPU],
        )
        self.joiner = ort.InferenceSession(
            str(model_dir / "joiner.int8.onnx"), sess_options=_options(), providers=[CPU],
        )
        self.encoder_inputs = [node.name for node in self.encoder.get_inputs()]
        self.decoder_inputs = [node.name for node in self.decoder.get_inputs()]
        self.joiner_inputs = [node.name for node in self.joiner.get_inputs()]
        meta = self.encoder.get_modelmeta().custom_metadata_map
        self.state_shape = (int(meta["pred_rnn_layers"]), 1, int(meta["pred_hidden"]))
        self.frame_seconds = 0.010 * int(meta["subsampling_factor"])
        self.normalize = meta["normalize_type"]
        if self.normalize not in ("", "per_feature") or int(meta["feat_dim"]) != 128:
            raise ValueError("Неподдерживаемые параметры акустических признаков Parakeet.")
        self.filterbank_options = _filterbank(self.normalize)
        self.tokens = {}
        with (model_dir / "tokens.txt").open(encoding="utf-8") as stream:
            for line in stream:
                token, index = line.rstrip("\r\n").rsplit(" ", 1)
                self.tokens[int(index)] = token
        # The metadata excludes <blk>, which is the final ID in tokens.txt.
        self.blank = int(meta["vocab_size"])
        if self.tokens.get(self.blank) != "<blk>" or len(self.tokens) != self.blank + 1:
            raise ValueError("Словарь не соответствует энкодеру Parakeet.")
        self.target_length = np.array([1], dtype=np.int32)

    def _features(self, audio):
        fbank = knf.OnlineFbank(self.filterbank_options)
        fbank.accept_waveform(16_000, np.asarray(audio, dtype=np.float32))
        fbank.input_finished()
        if fbank.num_frames_ready == 0:
            raise ValueError("Аудиофрагмент слишком короткий для Parakeet.")
        frames = np.stack([fbank.get_frame(i) for i in range(fbank.num_frames_ready)])
        if self.normalize:
            frames -= frames.mean(axis=0)
            frames /= np.sqrt(np.mean(np.square(frames), axis=0)) + 1e-5
        return np.ascontiguousarray(frames.T[np.newaxis], dtype=np.float32)

    def _predict(self, token, states):
        inputs = (np.array([[token]], dtype=np.int32), self.target_length, *states)
        prediction, _, h, c = self.decoder.run(None, dict(zip(self.decoder_inputs, inputs, strict=True)))
        return prediction, (h, c)

    def decode(self, audio):
        features = self._features(audio)
        length = np.array([features.shape[2]], dtype=np.int64)
        encoded, valid = self.encoder.run(None, dict(zip(self.encoder_inputs, (features, length), strict=True)))
        steps = int(valid.item())
        if not 0 <= steps <= encoded.shape[2]:
            raise ValueError("Энкодер Parakeet вернул некорректную длину записи.")

        zeros = np.zeros(self.state_shape, dtype=np.float32)
        prediction, states = self._predict(self.blank, (zeros, zeros))
        pieces, timestamps, durations = [], [], []
        frame = 0
        emitted = 0
        # See sherpa-onnx's DecodeOneTDT. A nonblank token can have zero
        # duration, allowing several subwords to occupy one acoustic frame.
        while frame < steps:
            acoustic = np.ascontiguousarray(encoded[:, :, frame:frame + 1])
            logits, = self.joiner.run(None, {
                self.joiner_inputs[0]: acoustic, self.joiner_inputs[1]: prediction,
            })
            logits = logits.reshape(-1)
            vocabulary_size = self.blank + 1
            token = int(np.argmax(logits[:vocabulary_size]))
            skip = int(np.argmax(logits[vocabulary_size:]))
            if token != self.blank:
                pieces.append(self.tokens[token])
                timestamps.append(frame * self.frame_seconds)
                durations.append(skip * self.frame_seconds)
                prediction, states = self._predict(token, states)
                emitted += 1
            if skip == 0 and (token == self.blank or emitted >= 5):
                skip = 1
            if skip:
                emitted = 0
            frame += skip

        return SimpleNamespace(
            text="".join(pieces).replace("▁", " ").strip(),
            tokens=pieces, timestamps=timestamps, durations=durations,
        )


def create_gpu_recognizer(model_dir, device_id):
    return _Recognizer(Path(model_dir), device_id)
