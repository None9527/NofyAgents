use rhai::Engine;
use rhai::packages::{
    ArithmeticPackage, BasicArrayPackage, BasicFnPackage, BasicIteratorPackage, BasicMapPackage,
    BasicMathPackage, BasicStringPackage, LogicPackage, MoreStringPackage, Package,
};

rhai::def_package! {
    /// Explicit pure capability package: excludes blocking `sleep` (`LanguageCorePackage`)
    /// and ambient wall-clock `timestamp` (`BasicTimePackage`).
    PureCorePackage(lib) :
        ArithmeticPackage,
        BasicMathPackage,
        LogicPackage,
        BasicStringPackage,
        MoreStringPackage,
        BasicIteratorPackage,
        BasicArrayPackage,
        BasicMapPackage,
        BasicFnPackage
    {}
}

thread_local! {
    static PURE_CORE_PACKAGE: PureCorePackage = PureCorePackage::new();
}

/// Register the shared pure Rhai core package onto a raw engine.
pub fn register_pure_core(engine: &mut Engine) {
    PURE_CORE_PACKAGE.with(|package| {
        package.register_into_engine(engine);
    });
}
