//! Content that the copies of a value own together.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::{Arc, OnceLock};

use crate::domain::accounting::Measure;

/// Immutable content with any number of owners.
///
/// A script cannot change a value, so copying one only adds an owner. What the
/// content measures is kept with it: a script that reads a large array in a
/// loop neither copies the array nor walks it again to check the budgets.
pub struct Shared<T>(Arc<Content<T>>);

#[derive(Clone)]
struct Content<T> {
    inner: T,
    measure: OnceLock<Measure>,
}

impl<T> Shared<T> {
    /// Where the measure of this content is kept once it is known.
    pub(crate) fn measure(&self) -> &OnceLock<Measure> {
        &self.0.measure
    }

    /// Take the content out if this is its only owner.
    pub(crate) fn try_into_inner(self) -> Option<T> {
        Arc::into_inner(self.0).map(|content| content.inner)
    }
}

impl<T: Clone> Shared<T> {
    /// The content by itself, copied only if it has other owners.
    pub fn into_inner(self) -> T {
        Arc::unwrap_or_clone(self.0).inner
    }

    /// Change the content for this owner only.
    pub(crate) fn make_mut(&mut self) -> &mut T {
        let content = Arc::make_mut(&mut self.0);
        content.measure.take();
        &mut content.inner
    }
}

impl<T> From<T> for Shared<T> {
    fn from(inner: T) -> Self {
        Self(Arc::new(Content {
            inner,
            measure: OnceLock::new(),
        }))
    }
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0.inner
    }
}

impl<A, T: FromIterator<A>> FromIterator<A> for Shared<T> {
    fn from_iter<I: IntoIterator<Item = A>>(items: I) -> Self {
        T::from_iter(items).into()
    }
}

impl<'a, T> IntoIterator for &'a Shared<T>
where
    &'a T: IntoIterator,
{
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        (**self).into_iter()
    }
}

impl<T: PartialEq> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        // Every value equals itself: none holds a floating-point number.
        Arc::ptr_eq(&self.0, &other.0) || **self == **other
    }
}

impl<T: Eq> Eq for Shared<T> {}

impl<T: Hash> Hash for Shared<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (**self).hash(state);
    }
}

impl<T: fmt::Debug> fmt::Debug for Shared<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}
