//! Compile-only primitives shared by the shim generator and the install-time
//! warm pass.
//!
//! Two code paths compile JavaScript to QuickJS module bytecode without ever
//! running it: `pir-gen-bytecode` (the embedded shim registry) and
//! [`super::warm`] (on-disk extension modules at install time). Both need the
//! same stub loader — a compile-only context has no real module graph — and
//! the same [`rquickjs::WriteOptions`], because a blob's meaning depends on
//! how it was written. Keeping one definition here is what stops the two
//! paths from drifting into writing blobs the runtime cannot read.

use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::{Ctx, Module, WriteOptions, WriteOptionsEndianness};

/// Resolver for compile-only contexts: every bare specifier resolves to
/// itself.
///
/// A module declared with `JS_EVAL_FLAG_COMPILE_ONLY` records its import
/// specifiers in the bytecode without resolving them (resolution happens at
/// instantiate time), so the stub never has to be correct — it only keeps the
/// compiler from failing when it walks the module record.
pub struct AnyResolver;

impl Resolver for AnyResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        _base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        Ok(name.to_owned())
    }
}

/// Loader for compile-only contexts: every import is an empty module.
pub struct StubLoader;

impl Loader for StubLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        Module::declare(
            ctx.clone(),
            name.as_bytes().to_vec(),
            "export default undefined;",
        )
    }
}

/// [`WriteOptions`] for the on-disk extension bytecode cache.
///
/// Both strips stay off, for the reasons the loader records at its write site:
/// `strip_debug` also drops each function's filename and QuickJS then rejects
/// dynamic `import()` with "no function filename for import()", and
/// `strip_source` turns `Function.prototype.toString()` into "[native code]"
/// for user code. The warm pass must write exactly these options, or a warmed
/// blob and a runtime-written blob would behave differently for the same key.
pub fn module_write_options() -> WriteOptions {
    WriteOptions {
        endianness: WriteOptionsEndianness::Native,
        strip_debug: false,
        strip_source: false,
        ..Default::default()
    }
}

/// [`WriteOptions`] for the embedded shim registry (`pir-gen-bytecode`).
///
/// The shims are ours, so their source text is dead once compiled and is
/// stripped; the debug table still has to stay (dynamic `import()` again).
pub fn shim_write_options() -> WriteOptions {
    WriteOptions {
        endianness: WriteOptionsEndianness::Native,
        strip_debug: false,
        strip_source: true,
        ..Default::default()
    }
}
