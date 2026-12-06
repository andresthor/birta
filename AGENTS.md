# birta — agent instructions

## Docs

- `README.md` is a landing page: pitch, install, quick start, a few key uses, links. Change it only through the `write-readme` skill, and keep it short.
- Feature detail belongs in `docs/`: `usage.md` (viewing, code view, stdin, static export, keep-alive), `diff.md` (diffs), `security.md` (what birta serves and refuses). Add a page when a feature fits none of them.
- A feature PR adds at most a line or two to the README: a feature bullet or a link. Everything else goes to `docs/`.
- Each fact lives in one place. Flags are documented by `birta --help`; link to it rather than listing them.

## Third-party licenses

Release archives ship `THIRD-PARTY-LICENSES` for the crates compiled into birta. After changing dependencies, regenerate it with [cargo-about](https://github.com/EmbarkStudios/cargo-about):

```sh
cargo about generate --locked --fail about.hbs -o THIRD-PARTY-LICENSES
```

Release archives also cover the npm packages bundled into the editor (`assets/editor.js`). `editor/build.mjs` writes their licences into `about.hbs`, so rebuild the editor (see `editor/README.md`) before regenerating the file.
