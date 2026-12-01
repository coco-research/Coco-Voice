# Model card: Qwen3 4B Instruct (Aug 2025)

| Field         | Value                                                                                                           |
| ------------- | --------------------------------------------------------------------------------------------------------------- |
| Model ID      | unsloth/Qwen3-4B-Instruct-2507-GGUF                                                                             |
| Base model    | https://huggingface.co/Qwen/Qwen3-4B-Instruct-2507 at revision cdbee75f17c01a7cc42f958dc650907174af0554         |
| Source        | https://huggingface.co/unsloth/Qwen3-4B-Instruct-2507-GGUF at revision a06e946bb6b655725eafa393f4a9745d460374c9 |
| Licence       | apache-2.0                                                                                                      |
| Released      | August 2025                                                                                                     |
| Architecture  | qwen3                                                                                                           |
| File          | Qwen3-4B-Instruct-2507-Q4_K_M.gguf                                                                              |
| Quantization  | Q4_K_M                                                                                                          |
| Size          | 2497281120 bytes (about 2.5 GB download; needs 4 GB RAM)                                                        |
| SHA-256       | 3605803b982cb64aead44f6c1b2ae36e3acdb41d8e46c8a94c6533bc4c67e597                                                |
| Languages     | en, zh, es, fr, de, ja, ko, pt, ru, ar                                                                          |
| Where it runs | runs locally (llama.cpp, on the user's computer)                                                                |

## What Coco Voice uses it for

Coco Voice uses it as the default on-device model for new downloads for optional transcript cleanup, meeting notes, and Ask. When the user corrects themselves while speaking ("scratch that", "I mean"), it keeps only what they meant; for meetings, it turns transcripts into structured summaries, decisions, actions, and open questions. It is downloaded only when the user chooses it in Settings, and the download is checked against the SHA-256 above. Users who already downloaded Qwen3 4B (Apr 2025) keep their existing file and selection without forced re-download.

## Source of these values

Generated from src-tauri/src/catalog/catalog.json; if the catalog row changes, update this card.
