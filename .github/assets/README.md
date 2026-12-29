# README assets

Light and dark feature cards and flow diagrams are self-contained SVGs. They use system fonts and do not load remote content. Update both theme variants together; keep the still frame meaningful when reduced motion disables animation.

The top README hero banner lives at `assets/readme/hero.svg`. The repository social-preview PNG lives at `.github/social-preview.png` (a separate 1280 × 640 image, so changing the hero banner does not update the social preview automatically).

## Demo preview

To re-record the original GIF on a fresh checkout, use Node.js and npm, a
running Docker Engine, and Playwright's Chromium (including its system
dependencies). The recorder resolves Playwright and Vite from
`client/frontend` and uses Docker to convert its recording to GIF.

From the repository root:

```bash
npm --prefix client/frontend ci
(cd client/frontend && npx playwright install chromium)
node website/scripts/record-demo.mjs
```

On Linux, use `npx playwright install --with-deps chromium` from
`client/frontend` if Chromium's system libraries are not already installed.

The preview is a shorter encoding of the actual recording, not a second theme
recording. To rebuild it from the committed GIF without recording the client
again, run the following from the repository root with FFmpeg (including the
`libwebp_anim` encoder) on your PATH:

```bash
ffmpeg -ignore_loop 1 -i assets/readme/demo.gif -an \
  -vf 'setpts=0.43*PTS,fps=7,scale=720:-2:flags=lanczos' \
  -c:v libwebp_anim -compression_level 6 -quality 44 -loop 0 .github/assets/demo.webp
```

Check the output size is below 1 MB and keep the original recording linked
for slower playback.
