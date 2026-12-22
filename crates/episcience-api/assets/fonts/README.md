# Fonts embedded in the PDF exports

DejaVu 2.37 (`LICENSE`), used by `src/pdf_text.rs`. printpdf embeds a font
whole, so each file is reduced to the characters lab notes need: Latin, Greek,
Cyrillic, super- and subscripts, the f-ligatures, punctuation, arrows,
mathematical operators and common symbols. Nothing else is changed. DejaVu Sans
Mono itself has no ℃, ℓ, ≪, ≫ or ﬀ, so the exports print their codes there. To
rebuild one from the released font with fontTools:

```sh
pyftsubset DejaVuSans.ttf --no-hinting --layout-features='' --notdef-outline \
  --unicodes='U+0020-007E,U+00A0-036F,U+0370-03FF,U+0400-04FF,U+1D00-1DBF,U+1E00-1EFF,U+2000-20CF,U+2100-23FF,U+2500-27FF,U+2980-2AFF,U+2C60-2C7F,U+FB00-FB06,U+FFFD' \
  --output-file=assets/fonts/DejaVuSans.ttf
```
