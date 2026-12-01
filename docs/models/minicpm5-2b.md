# Model card: MiniCPM5 2B (Sep 2026)

| Field         | Value                                                                                                |
| ------------- | ---------------------------------------------------------------------------------------------------- |
| Model ID      | openbmb/MiniCPM5-2B-GGUF                                                                             |
| Source        | https://huggingface.co/openbmb/MiniCPM5-2B-GGUF at revision 8ad02b786ab81e33d465e1c80562640c55ab2877 |
| Licence       | apache-2.0                                                                                           |
| Released      | September 2026                                                                                       |
| Architecture  | minicpm5 (GGUF `general.architecture`: llama)                                                        |
| File          | MiniCPM5-2B-Q4_K_M.gguf                                                                              |
| Quantization  | Q4_K_M                                                                                               |
| Size          | 1561318368 bytes (about 1.6 GB download; needs 3 GB RAM)                                             |
| SHA-256       | ec2d5801640099e97d8d7e8003ad4d81f336e757811f03a26173dddf386602fd                                     |
| Languages     | en, zh                                                                                               |
| Where it runs | runs locally (llama.cpp, on the user's computer)                                                     |

## What Coco Voice uses it for

Coco Voice offers MiniCPM5 2B (Sep 2026) as a smaller, faster on-device choice for optional transcript cleanup, meeting notes, and Ask. It downloads at roughly 1.6 GB (4-bit Q4_K_M) and produces more concise meeting notes faster on lower-RAM Macs. It is downloaded only when the user chooses it in Settings, and the download is checked against the SHA-256 above.

## Source of these values

Generated from src-tauri/src/catalog/catalog.json; if the catalog row changes, update this card.
