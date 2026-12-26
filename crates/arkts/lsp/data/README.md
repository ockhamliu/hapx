# HAPX permission catalog

`permissions.json` is the bundled, versioned permission catalog behind
`module.json5` `requestPermissions[].name` completion and hover. It carries 782
permission names with their factual catalog metadata. Names outside the catalog
are treated as unknown rather than invalid.

## Format

`schemaVersion` versions the JSON shape and `catalogVersion` names this data
snapshot (`hapx-permissions/1`). Every permission records:

* `name`, `level` and `grantMode` — the permission identity;
* `since` — the API level where the permission becomes available;
* optional `certificateBasedAuthorization`, `deprecatedFrom` and
  `deprecatedSince` — additional factual catalog data.

The loader also accepts optional `description`, `supportedDevices`,
`substitute` and `notes` fields for HAPX-authored prose, but the bundled file
currently omits descriptions, notes and substitute text. Descriptions are
optional; the catalog supplies names and facts rather than copied prose.

Entries are sorted by name. The language server reads the file with
`include_str!` and validates the schema version, catalog version, unique names
and required fields when the catalog is built; malformed bundled data is
reported as an unavailable catalog rather than silently serving a partial list.

## Behaviour

Completion and hover recognise only the string **value** of
`module.requestPermissions[].name` in a `module.json5` (the Stage `module`
wrapper and the flat compatibility spelling). They do not fire on `reason`,
`usedScene`, ability names, a `name` key, or any other string in the document.
An unknown name is left alone: it is not completed, not described, and not
reported as a diagnostic, because the catalog makes no claim about names
outside its scope.

A permission already declared elsewhere in the same `requestPermissions` array
is still offered — the array carries extra per-entry fields, so silently
hiding a declared name would make the candidate list depend on unrelated
entries — but the item's detail says `already declared` so the author can see
the duplication before inserting it.
