# HarmonyOS documentation lookup

Search before guessing Huawei URLs or enumerating the catalog:

1. `hapx doc search app.json5 --limit 5` searches the catalog and downloaded bodies. The first catalog lookup syncs it from Huawei's llms.txt indexes. Substitute the task's API/concept/filename. No result does not prove documentation is absent.
2. Fetch a section reference from results directly. For catalog-only results, `hapx doc ls arkts-immersive-light-sense-enable` downloads/indexes the page and lists headings.
3. `hapx doc fetch hapx://arkts-immersive-light-sense-enable#1` prints section 1. Substitute actual result IDs/sections; `hapx doc fetch arkts-immersive-light-sense-enable` prints the full page when needed.
4. Follow relevant links selectively; `hapx doc info arkts-immersive-light-sense-enable` reveals the web URL for attribution.

Page IDs are the last URL segment. `hapx://<id>#<section>` links are catalog references, not browser URLs; pass them to doc commands. Numeric paths identify directories. `doc ls` accepts sections to drill into subheadings.

For category exploration, `hapx doc ls` lists roots; `hapx doc tree 4.2 --depth 2` bounds a subtree.

## Freshness and indexing

- Once the catalog is cached, search works offline. Fetching and indexing a page adds sections and code blocks to later searches. Listing an outline downloads and indexes that page when needed.
- `hapx doc fetch 4.2.1.2 --refresh` redownloads one page and replaces its indexed body; substitute an actual reference.
- `hapx doc sync catalog` synchronizes the locally installed catalog.
- `hapx doc sync content` downloads missing bodies and builds the index; add `--force` for full redownload only. Avoid bulk sync for one lookup.

Cached Markdown backs the rebuildable full-text index. Keep search limits small and fetch relevant sections.

Use `hapx doc search AppMask --type code` to restrict results before the limit is applied; supported types are `catalog`, `content`, and `code`. Omit `--type` to search all types. Content and code searches use downloaded pages only.
