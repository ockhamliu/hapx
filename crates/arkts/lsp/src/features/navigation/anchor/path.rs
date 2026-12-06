use super::super::{
    AnchorTarget, Navigation,
    containers::{container_is_visible, is_scope_container, module_scope_identity},
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::symbol::Symbol;
use crate::features::resolver::symbols;
use crate::text::TextPosition;

impl<'a> Navigation<'a> {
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
