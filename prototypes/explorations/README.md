# Explorations

Each subdirectory answers one undecided UI question.

1. Create `explorations/<short-name>/index.html`.
2. Reuse `../../tokens.css`, and `../../preview.css` / `../../preview.js` when the catalog chrome is enough.
3. Use fake data only. Clicks may switch prototype states; they must not imply a live server.
4. Add a link on `../index.html`.
5. After the direction is accepted, implement it in the GPUI app and record the result in `docs/visual-evidence/`. The exploration can then stop changing.

Keep product constraints from `docs/architecture.md` section 12 when the exploration is of the real workspace: the first screen is an operable file workspace, density stays compact, and trust or conflict decisions stay explicit.
