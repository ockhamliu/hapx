# Mixed static ETS project

This project exercises one HarmonyOS tree in which grammar selection, module
language and cache identity must stay separate:

* `entry` is covered by a product that declares `arkTSVersion: "1.2"`, so its
  `.ets` sources, including `types.d.ets` if one is added later, use the
  explicit static ETS grammar;
* `shared` is covered by a product that declares `arkTSVersion: "1.1"`, so its
  `.ets` sources keep ordinary ArkTS 1.1;
* `entry/src/main/ets/model.ts`, `barrel.ts` and `types.d.ts` are TypeScript
  and never follow the `.ets` grammar selection.

The expected outputs are the HAPX local, hermetic results asserted in
`crates/hapx/tests/static_ets_mixed.rs`.

`build-profile.json5` deliberately puts `products` under `app.products` (the
DevEco manifest shape) while the language server accepts both that spelling and
a top-level `products` array.

`entry/src/main/ets/Page.ets` carries three observable facts:

* `c'a'` is accepted only by the static grammar;
* `1.5` assigned to `int` reports the static semantic code `2318`;
* the import of `widget` crosses a `.ts` barrel into a `.d.ts` declaration.

`entry/src/main/ets/pkg/a.ets` and `b.ets` declare the same package. The package
scope rule makes `Item` visible in `b.ets` without an import; ordinary ArkTS
1.1 does not parse the package header and answers no definition.

`shared/src/main/ets/Legacy.ets` is an ordinary ArkUI struct. Its decorator
diagnostics are a positive signal that the module did **not** move to the static
grammar when the session selected static ETS.
