# birta's editor bundle

`assets/editor.js` is CodeMirror 6 with markdown highlighting and `@replit/codemirror-vim`, built here into one minified script that birta embeds in its binary and serves under the page's nonce. The source is `src/editor.js`; the page's side is the edit-mode block in `assets/viewer.html`.

## Rebuild

```sh
cd editor
npm ci
npm run build
```

The build is reproducible from `package-lock.json`. It writes `../assets/editor.js`, prints its size, and rewrites the CodeMirror section of `../about.hbs` from the licence files of the packages that end up in the bundle. Then regenerate `THIRD-PARTY-LICENSES` (see `AGENTS.md`) and commit all three.

## Update a package

1. Set the new exact version in `package.json`, then `npm install` to update the lock file.
2. Rebuild as above.
3. Run the e2e suites `edit.spec.ts` and `editor.spec.ts`, and audit the new bundle: it must not fetch, `eval`, use `new Function` or `import()`.

A package other than CodeMirror's own, its markdown language and the vim keymap needs a reason: the bundle is part of birta's trusted code.
