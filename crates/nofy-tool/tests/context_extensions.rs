use std::path::PathBuf;
use std::sync::Arc;

use nofy_tool::runtime::{Cancellation, Cwd, SessionContext, ToolCallContext, TypedExtensions};
use tokio_util::sync::CancellationToken;

#[test]
fn extensions_insert_get_and_remove() {
    let mut ext = TypedExtensions::new();
    assert!(ext.is_empty());

    ext.insert(Cwd(PathBuf::from("/workspace")))
        .insert_arc(Arc::new(SessionContext("sess-1".into())));
    assert_eq!(ext.len(), 2);
    assert!(ext.contains::<Cwd>());
    assert_eq!(ext.get::<SessionContext>().unwrap().0, "sess-1");

    let removed = ext.remove::<Cwd>().unwrap();
    assert_eq!(removed.0, PathBuf::from("/workspace"));
    assert!(!ext.contains::<Cwd>());
}

#[test]
fn call_context_carries_cancellation_and_custom_values() {
    let token = CancellationToken::new();
    let mut ctx = ToolCallContext::default();
    ctx.insert(Cancellation(token.clone()));

    let stored = ctx.get::<Cancellation>().unwrap();
    assert!(!stored.0.is_cancelled());
    token.cancel();
    assert!(stored.0.is_cancelled());
}
