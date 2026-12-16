//! TypeScript for the one hand-written serde type in `v1.rs`. SDK-only: the
//! gateway's copy of `v1.rs` has no TypeScript.
use crate::v1::T1;

/// Renders as `T | null` (`ts(optional = nullable)` at each field), like `Option`.
impl<T: ts_rs::TS> ts_rs::TS for T1<T> {
    type WithoutGenerics = Self;
    type OptionInnerType = T;
    const IS_OPTION: bool = true;
    fn name(cfg: &ts_rs::Config) -> String {
        format!("{} | null", T::name(cfg))
    }
    fn inline(cfg: &ts_rs::Config) -> String {
        format!("{} | null", T::inline(cfg))
    }
    fn visit_dependencies(v: &mut impl ts_rs::TypeVisitor)
    where
        Self: 'static,
    {
        T::visit_dependencies(v);
    }
    fn visit_generics(v: &mut impl ts_rs::TypeVisitor)
    where
        Self: 'static,
    {
        T::visit_generics(v);
        v.visit::<T>();
    }
}
