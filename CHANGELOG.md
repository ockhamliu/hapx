# Changelog

## v0.0.1

### Formatting

- Format @interface declarations and generic struct heritage without splitting the keyword or losing the declaration body. ([#17](https://github.com/ockhamliu/hapx/pull/17))

### ArkTS LSP

- Support ArkTS `import lazy` in parsing, module resolution, references and rename. ([#18](https://github.com/ockhamliu/hapx/pull/18))
- Restrict ArkUI component and leading-dot syntax to verified rendering contexts and preserve following declarations when closing delimiters are missing. ([#19](https://github.com/ockhamliu/hapx/pull/19))
- Resolve exported annotation declarations across files and keep semicolon component-child separators out of child ranges. ([#17](https://github.com/ockhamliu/hapx/pull/17))
