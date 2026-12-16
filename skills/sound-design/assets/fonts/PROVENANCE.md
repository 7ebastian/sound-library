# Bundled Font Provenance (SIL OFL 1.1)

The single bundled font file in this directory is licensed under the SIL Open Font License 1.1 and downloaded from its official upstream repository for offline local video and interactive map rendering. See [OFL.txt](OFL.txt) for the full licence text and verbatim copyright notice.

| File | Family | Weights Used | Copyright / Upstream | Licence |
| --- | --- | --- | --- | --- |
| `GeistMono-VF.ttf` | Geist Mono | `400` Regular / `600` SemiBold (`wght: 100–900`) | Copyright 2024 The Geist Project Authors · https://github.com/vercel/geist-font | SIL OFL 1.1 |

## Embedded WOFF2 subset in HTML templates

`../acoustic-map-template.html` and `../composition-preview-template.html` embed a Latin WOFF2 subset of `GeistMono-VF.ttf` (version 1.701) directly as a data URL for zero-network offline rendering, accompanied by the full Geist Project Authors copyright notice and SIL OFL 1.1 license text in each template's stylesheet header.
