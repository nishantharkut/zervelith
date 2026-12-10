# Zervelith website

Static single-page site, no runtime dependencies or build step. Serve this directory with a static web server, or use the existing GitHub Pages workflow that uploads `./web-app`.

## Publishing
Replace the contents of the repository's `web-app/` directory with the contents of this folder. Keep `.github/workflows/pages.yml` and the existing Pages settings unchanged. All asset URLs are relative and work at a project subpath or custom domain.

## Interactions
- Real application screenshot gallery, full-screen viewer and keyboard navigation.
- Browser-only linked brightness and hardware floor calibration simulation.
- Engineering illustrations for monitor identity revalidation, pending hardware queue coalescing, GPU runtime-state checking and a single fan duty validation condition.
- Searchable feature directory, compatibility details and installation tabs.
- CSS and SVG animations with reduced-motion support; diagrams have phone-friendly vertical variants.

The simulated controls do not access hardware. The fan chart illustrates a single condition, not a safe or recommended curve. No comparative benchmarks or universal hardware support are claimed. Application screenshots come from the repository.

## Local development
`python3 -m http.server 8000` from this directory, then visit `http://localhost:8000`.
