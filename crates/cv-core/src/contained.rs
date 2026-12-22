//! One transcript's fault stays its own: work over a single source runs [`contained`], so a panic
//! while reading it is that source's error and not the end of the pass over all of them.
use anyhow::Result;
use std::cell::RefCell;

thread_local! {
    /// `Some` while this thread runs [`contained`] work: where its panic was, once there is one.
    static CAUGHT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// A panic in one session's read.
#[derive(Debug)]
pub struct Panicked(String);

impl std::fmt::Display for Panicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cv {}", self.0)
    }
}
impl std::error::Error for Panicked {}

/// Run `work`; a panic in it is its error, in one line with the place it came from.
pub fn contained<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let others = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            let ours = CAUGHT
                .with_borrow_mut(|caught| caught.as_mut().map(|line| *line = panic.to_string().replace('\n', " ")));
            if ours.is_none() {
                others(panic);
            }
        }));
    });
    let outer = CAUGHT.replace(Some(String::new()));
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    let line = CAUGHT.replace(outer).unwrap_or_default();
    done.unwrap_or_else(|payload| {
        // The hook ran on another thread when the work was spread over several.
        let said = || payload.downcast_ref::<String>().cloned();
        let line = Some(line)
            .filter(|line| !line.is_empty())
            .or_else(said)
            .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()));
        Err(Panicked(line.unwrap_or_else(|| "panicked".to_owned())).into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_is_an_error_in_one_line_with_its_place() {
        assert_eq!(contained(|| Ok(1)).unwrap(), 1);
        assert_eq!(
            contained::<()>(|| anyhow::bail!("plain")).unwrap_err().to_string(),
            "plain"
        );
        let nested = contained(|| {
            let inner = contained::<()>(|| panic!("the inner\nfault")).unwrap_err();
            assert!(inner.is::<Panicked>());
            Ok(inner.to_string())
        })
        .unwrap();
        assert!(
            nested.contains("contained.rs:") && nested.ends_with("the inner fault"),
            "{nested}"
        );
        let elsewhere = contained::<()>(|| match std::thread::spawn(|| panic!("over there")).join() {
            Ok(()) => Ok(()),
            Err(payload) => std::panic::resume_unwind(payload),
        });
        assert_eq!(elsewhere.unwrap_err().to_string(), "cv over there");
        let sliced = contained::<()>(|| Err(anyhow::anyhow!("{}", &"⇒"[1..]))).unwrap_err();
        assert!(sliced.to_string().contains("char boundary"), "{sliced}");
    }
}
