# Two-way binding SDK declaration fixture

Four declaration files in the SDK layout the language server reads
(`<root>/ets/...`). They give `tests/features/two_way_binding.rs` the
`ToggleOptions`, `BaseCustomComponent` and `Resource` surface, plus the
standard `Object` interface, that the `$$this.field` cases query.

- `ets/component/common.d.ts`
- `ets/component/toggle.d.ts`
- `ets/api/global/resource.d.ts`
- `ets/build-tools/ets-loader/node_modules/typescript/lib/lib.es5.d.ts`

The files are declaration copies for this test fixture; external documentation
links in their comments are removed. Their original copyright and license
headers are retained (Apache License 2.0).
