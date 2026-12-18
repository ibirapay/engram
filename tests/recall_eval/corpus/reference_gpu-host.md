---
name: gpu-host
description: The GPU host runs a Tesla V100 on CUDA 12.9
metadata:
  type: reference
---
The GPU host has a Tesla V100 on CUDA 12.9. CUDA 13 drops sm_70 so llama.cpp builds break after an upgrade; stay on 12.9.
