# OCR models

`text-detection.onnx` and `text-recognition.onnx` are the pre-trained models of the `ocrs` OCR engine, embedded in
the binary for built-in OCR (docs/DECISIONS.md ADR-010). They are redistributed unmodified.

- Source: https://github.com/robertknight/ocrs-models — downloaded from
  `https://ocrs-models.s3-accelerate.amazonaws.com/text-detection.onnx` and
  `https://ocrs-models.s3-accelerate.amazonaws.com/text-recognition.onnx`.
- License: **CC BY-SA 4.0** (https://creativecommons.org/licenses/by-sa/4.0/). The models are trained on the
  HierText dataset by Google Research (CC BY-SA 4.0) and inherit its license. This does not change the license of
  the rest of this project (MIT); the `ocrs` code itself is MIT or Apache-2.0.
- Attribution: Ocrs models (https://github.com/robertknight/ocrs-models), trained on the HierText dataset by Google
  Research. Licensed under CC BY-SA 4.0.
