# Project template contract

These JSON5 documents are the committed expected values for projects created by
`hapx new`. They are maintained as an independent contract: the tests compare
parsed values from the generated project with these documents, so comments and
formatting in a template cannot change the result unnoticed.

The files contain only project configuration fields. They do not contain
signing material, machine paths, user data, or third-party source text.

| Fixture | Contract |
| --- | --- |
| `project-build-profile-api26.json5` | Project build options for API 12 and later |
| `project-build-profile-api11.json5` | Project build options below API 12 |
| `project-build-profile-native-cpp.json5` | Project build options for the native C++ template |
| `entry-build-profile-arkts.json5` | Module build options for the ArkTS template |
| `entry-build-profile-native-cpp.json5` | Module build options for the native C++ template |
| `code-linter.json5` | Lint policy written for every generated application |

When a template changes, update the expected value only after reviewing the
generated project as a whole. The contract is intentionally limited to fields
whose values are stable across supported API levels.
