//! An [`Exit`] is the outcome of running an effect: ordinary data holding a
//! success value or the [`Cause`] of failure. It runs nothing.

use crate::Cause;
use crate::Defect;
use crate::cause::FiberId;

/// The outcome of an effect that already ran: success with a value, or failure
/// with a cause. Matching on it performs no I/O and needs no runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit<A, E, D = Defect> {
    /// The effect succeeded with this value.
    Success(A),
    /// The effect failed for this reason.
    Failure(Cause<E, D>),
}

impl<A, E> Exit<A, E> {
    /// A successful outcome.
    pub fn succeed(value: A) -> Self {
        Self::Success(value)
    }

    /// A typed-failure outcome.
    pub fn fail(error: E) -> Self {
        Self::Failure(Cause::fail(error))
    }

    /// A defect outcome. Never a typed error value.
    pub fn die(defect: Defect) -> Self {
        Self::Failure(Cause::die(defect))
    }

    /// True only for [`Exit::Success`].
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Success(_))
    }

    /// `Exit.interrupt`: an outcome interrupted by `fiber_id` (or by no
    /// known fiber).
    pub fn interrupt(fiber_id: Option<FiberId>) -> Self {
        Self::Failure(Cause::interrupt(fiber_id))
    }

    /// `Exit.asVoidAll`: success when every exit succeeded, otherwise one
    /// failure holding every failed exit's reasons, in order.
    pub fn as_void_all<I>(exits: I) -> Exit<(), E>
    where
        I: IntoIterator<Item = Self>,
    {
        let reasons: Vec<_> = exits
            .into_iter()
            .flat_map(|exit| match exit {
                Exit::Success(_) => Vec::new(),
                Exit::Failure(cause) => cause.reasons,
            })
            .collect();
        if reasons.is_empty() {
            Exit::Success(())
        } else {
            Exit::Failure(Cause::from_reasons(reasons))
        }
    }
}

/// The `Exit` module's combinators. Each is pure: it reshapes the recorded
/// outcome and runs nothing.
impl<A, E, D> Exit<A, E, D> {
    /// `Exit.failCause`: a failure with exactly this cause.
    pub fn fail_cause(cause: Cause<E, D>) -> Self {
        Self::Failure(cause)
    }

    /// `Exit.isFailure`.
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failure(_))
    }

    /// `Exit.hasFails`: a failure with at least one typed error.
    pub fn has_fails(&self) -> bool {
        matches!(self, Self::Failure(cause) if cause.has_fails())
    }

    /// `Exit.hasDies`: a failure with at least one defect.
    pub fn has_dies(&self) -> bool {
        matches!(self, Self::Failure(cause) if cause.has_dies())
    }

    /// `Exit.hasInterrupts`: a failure with at least one interruption.
    pub fn has_interrupts(&self) -> bool {
        matches!(self, Self::Failure(cause) if cause.has_interrupts())
    }

    /// `Exit.match`: `on_success` for a value, `on_failure` for a cause.
    pub fn match_<X>(
        self,
        on_success: impl FnOnce(A) -> X,
        on_failure: impl FnOnce(Cause<E, D>) -> X,
    ) -> X {
        match self {
            Self::Success(value) => on_success(value),
            Self::Failure(cause) => on_failure(cause),
        }
    }

    /// `Exit.map`: map the success value; a failure is unchanged.
    pub fn map<B>(self, f: impl FnOnce(A) -> B) -> Exit<B, E, D> {
        match self {
            Self::Success(value) => Exit::Success(f(value)),
            Self::Failure(cause) => Exit::Failure(cause),
        }
    }

    /// `Exit.mapError`: map every typed error in the cause; defects,
    /// interruptions and annotations are kept.
    pub fn map_error<E2>(self, f: impl Fn(E) -> E2) -> Exit<A, E2, D> {
        match self {
            Self::Success(value) => Exit::Success(value),
            Self::Failure(cause) => Exit::Failure(cause.map(f)),
        }
    }

    /// `Exit.mapBoth`: `on_success` for the value, `on_failure` for each
    /// typed error.
    pub fn map_both<B, E2>(
        self,
        on_success: impl FnOnce(A) -> B,
        on_failure: impl Fn(E) -> E2,
    ) -> Exit<B, E2, D> {
        match self {
            Self::Success(value) => Exit::Success(on_success(value)),
            Self::Failure(cause) => Exit::Failure(cause.map(on_failure)),
        }
    }

    /// `Exit.as`: replace the success value.
    pub fn as_<B>(self, value: B) -> Exit<B, E, D> {
        self.map(|_| value)
    }

    /// `Exit.asVoid`: drop the success value.
    pub fn as_void(self) -> Exit<(), E, D> {
        self.map(|_| ())
    }

    /// `Exit.zipRight`: `that` when this succeeded, otherwise this failure.
    pub fn zip_right<B>(self, that: Exit<B, E, D>) -> Exit<B, E, D> {
        match self {
            Self::Success(_) => that,
            Self::Failure(cause) => Exit::Failure(cause),
        }
    }

    /// `Exit.getSuccess`: the value of a success.
    pub fn get_success(self) -> Option<A> {
        match self {
            Self::Success(value) => Some(value),
            Self::Failure(_) => None,
        }
    }

    /// `Exit.getCause`: the cause of a failure.
    pub fn get_cause(self) -> Option<Cause<E, D>> {
        match self {
            Self::Success(_) => None,
            Self::Failure(cause) => Some(cause),
        }
    }

    /// `Exit.filterSuccess`, `filterValue`, `filterFailure` and
    /// `filterCause` in one Rust shape: the value, or the cause.
    pub fn into_result(self) -> Result<A, Cause<E, D>> {
        match self {
            Self::Success(value) => Ok(value),
            Self::Failure(cause) => Err(cause),
        }
    }

    /// `Exit.findErrorOption`: the first typed error of a failure.
    pub fn find_error_option(&self) -> Option<&E> {
        match self {
            Self::Success(_) => None,
            Self::Failure(cause) => cause.find_error_option(),
        }
    }

    /// `Exit.findError`: the first typed error, or this exit back when there
    /// is none (a success, or a failure without typed errors).
    pub fn find_error(self) -> Result<E, Self>
    where
        E: Clone,
    {
        match self.find_error_option().cloned() {
            Some(error) => Ok(error),
            None => Err(self),
        }
    }

    /// `Exit.findDefect`: the first defect, or this exit back when there is
    /// none.
    pub fn find_defect(self) -> Result<D, Self>
    where
        D: Clone,
    {
        let defect = match &self {
            Self::Success(_) => None,
            Self::Failure(cause) => cause.find_defect().cloned(),
        };
        defect.ok_or(self)
    }
}

impl<A, E, D> From<Exit<A, E, D>> for Result<A, Cause<E, D>> {
    fn from(exit: Exit<A, E, D>) -> Self {
        exit.into_result()
    }
}

/// Tag-compatible rendering (`Success(1)`, `Failure(Cause([Fail("e")]))`).
/// Values render with `Debug`, matching the tag's inspect for the covered
/// shapes (strings quoted, numbers bare).
impl<A: std::fmt::Debug, E: std::fmt::Debug, D: std::fmt::Display> std::fmt::Display
    for Exit<A, E, D>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Exit::Success(value) => write!(f, "Success({value:?})"),
            Exit::Failure(cause) => write!(f, "Failure({cause})"),
        }
    }
}
