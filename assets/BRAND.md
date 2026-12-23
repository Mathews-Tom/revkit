# RevKit visual identity

Treat a review as a proof sheet: give the diff a numbered margin, bracket the cited line, and link that line to its finding. The bracket points to evidence; it never signals that a review passed.

- **Obsidian `#0B0D10`**, **surface `#13161C`**, and **border `#252B38`** form the dark palette. **Primary ink `#F3F5F8`** is for headings and foreground text; **muted ink `#9AA4B5`** and **dim ink `#6E788A`** are for context.
- Reserve **signal vermilion `#FF4D3D`** (gradient `#FF5C4D` to `#E63928`) and its **12% wash** for the proof bracket, cited line, and linked finding. Do not use it for generic additions or a pass state.
- Set the wordmark as **RevKit**, in a heavy sans-serif with tight tracking. Use monospace for file paths, line numbers, and terminal output. Keep the command and package name lowercase: `revkit`. SVGs use local font fallbacks and load no external resources.

## Assets

- [`logo.svg`](logo.svg): 128 px project mark for headers and larger placements.
- [`logo-small.svg`](logo-small.svg): flat proof mark for 16–24 px uses. Keep the bracket, context lines, and evidence square; omit the gradient, glow, border, and wash.
- [`bot-logo.svg`](bot-logo.svg): 128 px companion avatar for RevKitBot, not the project mark.
- [`title.svg`](title.svg): 400 × 90 wordmark with adaptive light and dark ink.
- [`banner.svg`](banner.svg): 1280 × 336 wide brand lockup and example diff.
- [`social-preview.svg`](social-preview.svg) and [`social-preview.png`](social-preview.png): editable and exported 1200 × 630 social card.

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
