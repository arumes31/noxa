# README assets

Light and dark banners, feature cards and flow diagrams are self-contained SVGs. They use system fonts and do not load remote content. Update both theme variants together; keep the still frame meaningful when reduced motion disables animation.

The repository social-preview PNG lives at `.github/social-preview.png`. As it is a separate 1280 × 640 image, changing a banner does not update the social preview automatically.

Regenerate the original GIF with `node website/scripts/record-demo.mjs`, then encode the compact preview from the repository root:

```bash
ffmpeg -ignore_loop 1 -i assets/readme/demo.gif -an \
  -vf "setpts=0.43*PTS,fps=10,scale=800:-2:flags=lanczos" \
  -c:v libwebp_anim -compression_level 6 -quality 62 -loop 0 .github/assets/demo.webp
```

The preview is a shorter encoding of the captured client, not a second theme recording.

The demo is a compact encoding of the actual recorded client, not a second theme recording. Regenerate the original GIF with `node website/scripts/record-demo.mjs`, then run this from the repository root:

```bash
ffmpeg -ignore_loop 1 -i assets/readme/demo.gif -an \
  -vf 'setpts=0.43*PTS,fps=7,scale=720:-2:flags=lanczos' \
  -c:v libwebp_anim -compression_level 6 -quality 44 -loop 0 .github/assets/demo.webp
```

Check the output size is below 1 MB and keep the original recording linked for slower playback.
