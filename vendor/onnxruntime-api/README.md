# ONNX Runtime C API Headers (v1.20.1)

Minimal MIT-licensed C API headers (`onnxruntime_c_api.h` and `dml_provider_factory.h`)
from Microsoft ONNX Runtime (`microsoft/onnxruntime`, tag `v1.20.1`).

Eclipse dynamically loads `onnxruntime.dll` / `libonnxruntime.so` at runtime from
`<app_dir>/ai/runtimes/` (downloaded on demand by the user) so no runtime binaries
or model weights are bundled in the Eclipse distribution.
