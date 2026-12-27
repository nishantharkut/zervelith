# Zervelith website

Static site with no runtime dependencies or build step.

- `index.html`, `script.js`: the main page, with the screenshot tabs, brightness simulation and install commands.
- `engineering.html`, `engineering.js`, `engineering.css`: "How it works", with the interactive diagrams.
- `style.css`, `common.js`: shared by both pages.
- `assets/fonts/`: the Latin subset of Ubuntu Sans as served by Google Fonts, under the Ubuntu Font Licence in the same folder.

## Publishing
[`.github/workflows/pages.yml`](../.github/workflows/pages.yml) deploys this folder to GitHub Pages whenever `web-app/**` changes on `main`. Asset URLs are relative. Canonical and social preview URLs point to `https://nishantharkut.github.io/zervelith/`.

## When you publish a release
Update these in `index.html` and `script.js`:
- the version number, download file names and the command in step 3 (0.3.0 uses `tuf-gui`, later releases use `zervelith`);
- the "Known problem in 0.3.0" notice, which can go once the Responsive preset fix is released;
- the Arch note, once `packaging/aur` builds from the new release tag.

## Animations
Every loop shows something the app does. Elements marked `data-live` animate only while on screen, "Pause animations" stops them all and is remembered, and the system reduced-motion setting turns them off. Prefer `transform` and `opacity`, so the page stays light on laptops.

## Accuracy
The bytes in the Rust section must match `build_set_vcp_packet` in `crates/ddcci-linux/src/transport.rs`, and the example must use that crate's real API. The simulations never access hardware, and the fan chart shows one check, not a recommended curve. Describe only what the released version does. Screenshots come from the repository.

## Local development
Run `python3 -m http.server 8000` in this directory, then open `http://localhost:8000`.
