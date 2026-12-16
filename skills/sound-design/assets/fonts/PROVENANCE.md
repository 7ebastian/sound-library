# Bundled Font Provenance (SIL OFL 1.1)

All font files in this directory are SIL Open Font License 1.1 monospaced families downloaded from official upstream repositories for offline local video and interactive map rendering. See [OFL.txt](OFL.txt) for the full licence text and verbatim copyright notices.

| File | Family | Weights Used | Copyright / Upstream | Licence |
| --- | --- | --- | --- | --- |
| `GeistMono-VF.ttf` | Geist Mono (default) | `400` Regular / `600` SemiBold (`wght: 100–900`) | Copyright 2024 The Geist Project Authors · https://github.com/vercel/geist-font | SIL OFL 1.1 |
| `DMMono-Regular.ttf`, `DMMono-Medium.ttf` | DM Mono | `400` Regular / `500` Medium | Copyright 2020 The DM Mono Project Authors · https://github.com/googlefonts/dm-mono | SIL OFL 1.1 |
| `IBMPlexMono-Regular.ttf`, `IBMPlexMono-SemiBold.ttf` | IBM Plex Mono | `400` Regular / `600` SemiBold | Copyright © 2017 IBM Corp. (Reserved Font Name `"Plex"`) · https://github.com/googlefonts/plex | SIL OFL 1.1 |

## Embedded WOFF2 subset in `acoustic-map-template.html`

`../acoustic-map-template.html` embeds a Latin WOFF2 subset of `GeistMono-VF.ttf` (version 1.701) directly as a data URL for zero-network offline rendering, accompanied by the full Geist Project Authors copyright notice and SIL OFL 1.1 license text in the template stylesheet header.
