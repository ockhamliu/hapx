use super::super::{
    AnchorTarget, Navigation,
    containers::{container_is_visible, is_scope_container, module_scope_identity},
    tokens::{caret_offset, in_package_header},
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::symbol::Symbol;
use crate::features::resolver::symbols;
use crate::text::{TextPosition, TextRange};

impl<'a> Navigation<'a> {
    /// Whether the caret sits in any package header of `uri` (including a
    /// duplicate or namespace-nested header that supplies no package identity).
    ///
    /// Feature entries consult this before their caret fallbacks: an anchor
    /// `None` is normally "unresolved, try the next reader", but a package
    /// header is a positive no-symbol answer and must not fall through to a
    /// same-named member.
    pub(crate) fn package_header_at(&self, uri: &str, position: lsp_types::Position) -> bool {
        let Some(file) = self.graph.load_uri(uri) else {
            return false;
        };
        let offset = caret_offset(&file.document, position);
        in_package_header(&file, TextRange::empty(offset))
    }

    /// The namespace/enum declaration a **namespace path's head** names: the
    /// file's declaration of `name` a qualifier can be read against.
    ///
    /// The head must be *visible* at `offset`. The bare-name resolution either
    /// answers this very declaration, answers nothing, or answers a
    /// **module-scope** declaration — the declaration-merging shape
    /// `function route(…)` beside `namespace route`, where the qualified read
    /// is the namespace meaning, so `route.unit` binds the namespace and a
    /// rename of either half keeps the file resolvable. A binding that shadows
    /// the name in a nested scope (`function f(route: Box) { route.v }`) is no
    /// namespace, and an import binding (another file's namespace,
    /// `R0-MEMBER-EXPORTED-BODY-NEEDS-TABLE`'s territory) is not resolved
    /// here.
    pub(super) fn path_container<'c>(
        &self,
        file: &'c LoadedModule,
        name: &str,
        offset: TextPosition,
    ) -> Option<&'c Symbol> {
        if in_package_header(file, TextRange::empty(offset)) {
            return None;
        }
        let bare = self.resolve_bare(file, name, offset);
        symbols(&file.scope).into_iter().find(|symbol| {
            symbol.name == name
                && is_scope_container(symbol)
                && container_is_visible(file, symbol, offset)
                && match &bare {
                    None => true,
                    Some(AnchorTarget::Local { name_range, .. }) => {
                        *name_range == symbol.identity || module_scope_identity(file, *name_range)
                    }
                    Some(AnchorTarget::Imported { .. }) => false,
                }
        })
    }
}
