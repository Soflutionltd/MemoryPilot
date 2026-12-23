# Third-party notices

MemoryPilot itself is under the [Soflution Source Available License](LICENSE).
The models it downloads on first use keep their own licence, given here.

## MemoryPilot Embed 1 (embeddings)

The files of the `model-embed-v1` release are a modified redistribution of
[EmbeddingGemma 2](https://huggingface.co/google/embeddinggemma-2) by Google
DeepMind, under the [Apache License 2.0](https://www.apache.org/licenses/LICENSE-2.0),
from the int8 and 4-bit ONNX exports of
[onnx-community/embeddinggemma-2-ONNX](https://huggingface.co/onnx-community/embeddinggemma-2-ONNX)
at revision `daa72c51243991dfcaf9f9137d2c573d8f7790c0`.

Changes made by Soflution:

- the graphs run their quantized matrix products with integer kernels
  (`accuracy_level = 4`);
- the files are renamed, and the graphs point to the new names;
- the weights and the tokenizer are byte-for-byte those of the export.

The publisher asks that deployments follow its
[Prohibited Use Policy](https://ai.google.dev/gemma/prohibited_use_policy).
Google does not endorse MemoryPilot.

## multilingual-reranker-small (reranking)

[multilingual-reranker-small](https://huggingface.co/Horizon-Labs/multilingual-reranker-small),
Copyright 2026 Horizon Labs, [Apache License 2.0](https://www.apache.org/licenses/LICENSE-2.0),
fine-tuned from mmBERT-small (MIT, Johns Hopkins University CLSP). Its int8 graph
and tokenizer are mirrored unmodified, with their `LICENSE` and `NOTICE`, in the
[`model-horizon-small-v1`](https://github.com/Soflutionltd/MemoryPilot/releases/tag/model-horizon-small-v1)
release of this repository.

## roberta-base-squad2 (opt-in answer reader)

[deepset/roberta-base-squad2](https://huggingface.co/deepset/roberta-base-squad2), CC-BY-4.0.
