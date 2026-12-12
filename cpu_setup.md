# Setup

- **yt (CPU-only):** `ikawrakow/ik_llama.cpp` (`~/ik_llama.cpp/build/bin/llama-server`) with AVX-512 VNNI repacking (`-rtr`), 6–8 physical cores pinned (capped at `3.0 GHz` chill mode). RAM speed is the bottleneck, not CPU. Adapters: enabled for low bit quant.

  | Model | Script | Notes |
  |---|---|---|
  | Swift-Qwen4-35B-A3B NanoPlus-V3 | `qwen4-ik.sh` | `-dple -rtr` + MTP (`n_max=1`), ~15.5–19.4 t/s |
