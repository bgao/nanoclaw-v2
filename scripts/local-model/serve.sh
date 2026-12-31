#!/bin/bash
# Serves Mistral 5 Nano on localhost only. Extra llama-server flags can be appended.
B="$(dirname "$(readlink -f "$0")")"; L=$B/ollama/lib/ollama
export LD_LIBRARY_PATH=$L:$L/cuda_v13 GGML_BACKEND_PATH=$L/cuda_v13/libggml-cuda.so
exec $L/llama-server -m $B/gguf/NemoChonk-Nano-95B-A7B-Preview-MXFP4.gguf --alias mistral-5-nano \
  --mmproj $B/gguf/mmproj-NemoChonk-Nano-95B-A7B-Preview-Q8_0.gguf \
  --host 127.0.0.1 --port 8089 --ctx-size 131072 --parallel 1 --threads 8 --ubatch-size 4096 --batch-size 8192 \
  --temp 1.0 --top-p 1.0 --min-p 0.005 --fit off -ngl all -cmoe -lm dio --moe-cache-mib 2200 --moe-cache-cpu-share 0 --cache-ram 3072 "$@"
