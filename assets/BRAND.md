# Revkit visual identity

Treat a review as a proof sheet. Give the diff a numbered margin, bracket the referenced line, and put the finding beside it. The bracket is the mark: it points to evidence and never signals that a review passed.

- **Paper `#F6F0E5`** and **ink `#221E1A`** make up the page. **Muted ink `#62554A`** is for context and deleted lines. **Proof red `#A02B21`** and **proof wash `#F0DAD0`** are reserved for the cited line and its finding, not additions in general.
- Set the `revkit` wordmark in bold Georgia. Use Helvetica for prose and Menlo for paths, line numbers, and literal CLI output. SVGs reference local fallbacks and load no external resources.
- Use [`logo.svg`](logo.svg) as the icon, [`banner.svg`](banner.svg) in the README, and [`social-preview.svg`](social-preview.svg) as the editable 1200 × 630 social card. [`social-preview.png`](social-preview.png) is the export.

## Demo

[`demo.gif`](demo.gif) excerpts a real Revkit 0.5.2 run against a synthetic two-file Git comparison. A scripted reviewer returned one finding. Revkit resolved it to `preview.py:2`, settled both paths, and exited with findings (2). The run used an isolated home and denied network access; no model calls were made. The storyboard excerpts stdout and omits hashes for legibility. It illustrates Revkit’s reporting, not a model’s review ability.

[`demo.svg`](demo.svg) is the editable storyboard. From the repository root, export with `rsvg-convert`, `xmllint`, and ImageMagick:

```sh
(
  set -eu
  tmp=$(mktemp -d)
  trap 'rm -r "$tmp"' EXIT
  set --
  for shot in shot-01 shot-02 shot-03; do
    rsvg-convert --export-id "$shot" assets/demo.svg -o "$tmp/$shot.png"
    delay=$(xmllint --xpath "string(//*[@id='$shot']/@data-delay)" assets/demo.svg)
    set -- "$@" -delay "$delay" "$tmp/$shot.png"
  done
  magick "$@" -colors 64 -loop 0 -layers Optimize assets/demo.gif
  rsvg-convert assets/social-preview.svg -o assets/social-preview.png
)
```
