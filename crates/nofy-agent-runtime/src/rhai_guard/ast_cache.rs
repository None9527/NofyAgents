//! Shared bounded compile-cache implementation, not a shared cache instance.
//! Each executor keeps its own thread-local cache and compilation identity.
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

pub const AST_CACHE_CAPACITY: usize = 128;

pub struct AstCache<K>(RefCell<VecDeque<(K, Rc<rhai::AST>)>>);

impl<K: Eq> AstCache<K> {
    pub const fn new() -> Self {
        Self(RefCell::new(VecDeque::new()))
    }

    pub fn get_or_compile<E>(
        &self,
        key: K,
        compile: impl FnOnce() -> Result<rhai::AST, E>,
    ) -> Result<Rc<rhai::AST>, E> {
        let hit = {
            let mut cache = self.0.borrow_mut();
            cache.iter().position(|(k, _)| k == &key).and_then(|index| {
                let entry = cache.remove(index)?;
                let ast = entry.1.clone();
                cache.push_back(entry);
                Some(ast)
            })
        };
        if let Some(ast) = hit {
            return Ok(ast);
        }
        // No borrow during compilation; a failed compilation never inserts.
        let ast = Rc::new(compile()?);
        let mut cache = self.0.borrow_mut();
        if cache.len() >= AST_CACHE_CAPACITY {
            cache.pop_front();
        }
        cache.push_back((key, ast.clone()));
        Ok(ast)
    }

    pub fn entry_count(&self) -> usize {
        self.0.borrow().len()
    }
}

impl<K: Eq> Default for AstCache<K> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_keys_lru_failed_compile_and_instance_isolation() {
        let one = AstCache::new();
        let two = AstCache::new();
        let engine = rhai::Engine::new_raw();
        let compile = || engine.compile("42");
        let first = one.get_or_compile(0, compile).unwrap();
        assert!(!Rc::ptr_eq(
            &first,
            &two.get_or_compile(0, compile).unwrap()
        ));
        for i in 1..AST_CACHE_CAPACITY {
            one.get_or_compile(i, compile).unwrap();
        }
        let low = one.get_or_compile(1, compile).unwrap();
        assert!(Rc::ptr_eq(&first, &one.get_or_compile(0, compile).unwrap()));
        assert!(
            one.get_or_compile(AST_CACHE_CAPACITY, || engine.compile("let"))
                .is_err()
        );
        assert_eq!(one.entry_count(), AST_CACHE_CAPACITY);
        assert!(Rc::ptr_eq(&low, &one.get_or_compile(1, compile).unwrap()));
        // Keep 0 hot, make 1 the oldest again, and overflow.
        for i in 2..AST_CACHE_CAPACITY {
            one.get_or_compile(i, compile).unwrap();
        }
        one.get_or_compile(0, compile).unwrap();
        one.get_or_compile(AST_CACHE_CAPACITY, compile).unwrap();
        assert!(Rc::ptr_eq(&first, &one.get_or_compile(0, compile).unwrap()));
        assert!(!Rc::ptr_eq(&low, &one.get_or_compile(1, compile).unwrap()));
    }
}
