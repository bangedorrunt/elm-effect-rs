//! Law L1: an [`Effect`] is a value describing work, not work itself.
//!
//! The [`Step`] state machine is private: user code can build descriptions
//! but never matches on them. Interpretation happens in exactly one place,
//! [`Effect::run_sync`], which runs descriptions with no async operations to
//! completion. The fiber/async executor (Phase 1, runtime bead) drives this
//! same machine.

use crate::{Cause, Defect, Exit, Provide, Reason};
use std::any::Any;
use std::collections::HashSet;
use std::marker::PhantomData;
use std::sync::Arc;

pub(crate) mod sealed {
    pub trait Sealed {}
    impl Sealed for () {}
}

/// Marker for the environment an effect needs. Only `()` exists in this wave;
/// the tuple machinery lands in Phase 2. Sealed so downstream crates cannot
/// invent requirements the interpreter does not understand.
pub trait Requirement: sealed::Sealed + Send + 'static {}
impl Requirement for () {}

/// A value travelling through the trampoline. The concrete type is known to
/// the [`Frame`] that resumes it, never to the loop, which is why the loop can
/// run a `flat_map` chain of any depth on one stack frame per step.
pub(crate) struct Erased(Box<dyn Any + Send>);

/// The next thing the interpreter should do.
pub(crate) enum Drive<E> {
    /// A value is ready for the innermost pending frame.
    Done(Erased),
    /// Nothing below this can run: unwind every pending frame.
    Fail(Cause<E>),
    /// Run `advance` next; its value resumes `frame`.
    Pending {
        advance: Advance<E>,
        frame: Box<dyn Frame<E>>,
    },
}

/// One pending continuation, held by the loop instead of the call stack.
pub(crate) trait Frame<E>: Send {
    fn resume(self: Box<Self>, value: Erased) -> Drive<E>;
}

/// A thunk the loop calls to advance one step. It owns the concrete types the
/// loop cannot name, and returns without recursing.
pub(crate) type Advance<E> = Box<dyn FnOnce() -> Drive<E> + Send>;

/// Runs one erased step to completion. Object-safe so `FlatMap`/`FoldE`
/// can hide their input type; implemented only inside this module, plus the
/// few combinators that own their own loop.
pub(crate) trait ErasedStep<A: Send + 'static, E: Send + 'static>: Send {
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>>;

    /// Take one step under the interpreter loop.
    ///
    /// The default runs `run_erased` and reports its answer, which is right
    /// for every atomic step. A step that would otherwise interpret a child by
    /// recursion - `flat_map` is the one that matters - answers
    /// [`Drive::Pending`] instead, so nesting depth costs stack depth nowhere.
    fn drive(self: Box<Self>, scope: &crate::service::Services) -> Drive<E> {
        match self.run_erased(scope) {
            Ok(a) => Drive::Done(Erased(Box::new(a))),
            Err(cause) => Drive::Fail(cause),
        }
    }
}

struct FlatMap<D: Send + 'static, A, E: Send + 'static, R: Requirement, F> {
    first: Effect<D, E, R>,
    cont: F,
    env: crate::service::Services,
    marker: PhantomData<fn() -> A>,
}

impl<D, A, E, R, F> ErasedStep<A, E> for FlatMap<D, A, E, R, F>
where
    D: Send + 'static,
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
    F: FnOnce(D) -> Effect<A, E, R> + Send + 'static,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>> {
        let Self {
            first, cont, env, ..
        } = *self;
        let inner = crate::service::merged_services(scope, &env);
        match first.run_sync_with(&inner) {
            Ok(d) => cont(d).run_sync_with(&inner),
            Err(cause) => Err(cause),
        }
    }

    fn drive(self: Box<Self>, scope: &crate::service::Services) -> Drive<E> {
        let Self {
            first, cont, env, ..
        } = *self;
        let inner = crate::service::merged_services(scope, &env);
        let advance_env = Arc::clone(&inner);
        Drive::Pending {
            advance: Box::new(move || enter_effect(first, &advance_env)),
            frame: Box::new(ContFrame {
                cont,
                env: inner,
                marker: PhantomData,
            }),
        }
    }
}

/// The `cont` half of a `flat_map`, waiting for `first`'s value.
struct ContFrame<D: Send + 'static, A, E: Send + 'static, R: Requirement, F> {
    cont: F,
    env: crate::service::Services,
    marker: PhantomData<fn() -> (A, E, R, D)>,
}

impl<D, A, E, R, F> Frame<E> for ContFrame<D, A, E, R, F>
where
    D: Send + 'static,
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
    F: FnOnce(D) -> Effect<A, E, R> + Send + 'static,
{
    fn resume(self: Box<Self>, value: Erased) -> Drive<E> {
        let Self { cont, env, .. } = *self;
        // The loop only ever hands a frame the value its own step produced, so
        // a mismatch is an interpreter bug, reported as a defect rather than
        // a panic a caller could not act on.
        let Ok(value) = value.0.downcast::<D>() else {
            return Drive::Fail(Cause::die(Defect::new(
                "interpreter resumed a continuation with the wrong value type",
            )));
        };
        let next = cont(*value);
        enter_effect(next, &env)
    }
}

/// Effect 4's `Effect.suspend`: build the description on interpretation.
struct Defer<A, E, R: Requirement, F> {
    build: F,
    marker: PhantomData<fn() -> (A, E, R)>,
}

impl<A, E, R, F> ErasedStep<A, E> for Defer<A, E, R, F>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
    F: FnOnce() -> Effect<A, E, R> + Send + 'static,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>> {
        (self.build)().run_sync_with(scope)
    }

    fn drive(self: Box<Self>, scope: &crate::service::Services) -> Drive<E> {
        enter_effect((self.build)(), scope)
    }
}

struct FoldE<A: Send + 'static, E: Send + 'static, B, E2, R: Requirement, FS, FF> {
    first: Effect<A, E, R>,
    on_success: FS,
    on_failure: FF,
    env: crate::service::Services,
    marker: PhantomData<fn() -> (B, E2)>,
}

impl<A, E, B, E2, R, FS, FF> ErasedStep<B, E2> for FoldE<A, E, B, E2, R, FS, FF>
where
    A: Send + 'static,
    E: Send + 'static,
    B: Send + 'static,
    E2: Send + 'static,
    R: Requirement,
    FS: FnOnce(A) -> Effect<B, E2, R> + Send + 'static,
    FF: FnOnce(Cause<E>) -> Effect<B, E2, R> + Send + 'static,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<B, Cause<E2>> {
        let Self {
            first,
            on_success,
            on_failure,
            env,
            ..
        } = *self;
        let inner = crate::service::merged_services(scope, &env);
        match first.run_sync_with(&inner) {
            Ok(a) => on_success(a).run_sync_with(&inner),
            Err(cause) => on_failure(cause).run_sync_with(&inner),
        }
    }
}

/// `Effect.catchCause` in Effect 4, as its own step rather than a [`FoldE`].
///
/// Effect 4 delivers an externally requested interrupt at the fiber's boundary,
/// so the handler is never offered a cause that only says "you were
/// interrupted" (`catch + ensuring + interrupt` is the row that pins it).
/// This crate's fold runs the inner effect to completion and hands every cause
/// to the handler, so the rule has to live in the step: a cause carrying an
/// interrupt, seen while the fiber itself carries an interrupt request, is
/// re-raised unhandled. `ensuring` and `onExit` stay on [`FoldE`] and keep
/// observing the interrupt, which is the other half of that row.
struct CatchCause<A: Send + 'static, E: Send + 'static, R: Requirement, F> {
    inner: Effect<A, E, R>,
    on_cause: F,
    env: crate::service::Services,
}

impl<A, E, R, F> ErasedStep<A, E> for CatchCause<A, E, R, F>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
    F: FnOnce(Cause<E>) -> Effect<A, E, R> + Send + 'static,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>> {
        let Self {
            inner,
            on_cause,
            env,
        } = *self;
        let services = crate::service::merged_services(scope, &env);
        match inner.run_sync_with(&services) {
            Ok(value) => Ok(value),
            Err(cause) => {
                // An interrupt from outside skips the handler only where it
                // can land: inside an uninterruptible region Effect 4 still
                // offers the cause to `catchCause`.
                if cause.is_interrupted()
                    && ambient_fiber(&services)
                        .is_some_and(|fiber| fiber.is_interrupted() && !fiber.is_masked())
                {
                    return Err(cause);
                }
                on_cause(cause).run_sync_with(&services)
            }
        }
    }
}

/// Runs an inner effect under a scope minted for that run, then closes the
/// scope. Every exit path closes: success, typed failure, defect, interrupt.
struct Scoped<A: Send + 'static, E: Send + 'static, R: Requirement> {
    inner: Effect<A, E, R>,
    env: crate::service::Services,
}

impl<A: Send + 'static, E: Send + 'static, R: Requirement> ErasedStep<A, E> for Scoped<A, E, R> {
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>> {
        let Self { inner, env } = *self;
        let outer = crate::service::merged_services(scope, &env);
        // Minted per run, never shared: a description is a value, so running
        // it twice must not let the first run's scope observe the second's.
        let fresh = Arc::new(crate::Scope::new(crate::fiber::next_id().0));
        let mut maps = (*outer).clone();
        maps.replace_tag(
            <crate::scope::ScopeTag as crate::ServiceTag>::ID,
            Arc::new(Arc::clone(&fresh)),
        );
        let Effect { step, .. } = inner;
        let body = Effect {
            step,
            // The run carries no requirements of its own: the merged map
            // below is the whole environment, so nothing can be `Use`-read
            // that the parent did not already provide.
            services: crate::service::empty_services(),
            marker: PhantomData::<R>,
        };
        let out = body.run_sync_with(&Arc::new(maps));
        // Close after the run, on every path: the scope interrupts its
        // members and runs finalizers LIFO, exactly once. The body's outcome
        // is handed over, so an exit-aware finalizer can commit or roll back
        // on success, failure, or interruption.
        let scope_exit = crate::ScopeExit::from_result(&out);
        let spills = fresh.close_with(&scope_exit);
        match out {
            Ok(value) => {
                if spills.is_empty() {
                    Ok(value)
                } else {
                    // A failed finalizer is a defect, never a typed failure:
                    // it did not come from the body's own error channel.
                    let mut spills = spills.into_iter();
                    let mut cause = Cause::die(spills.next().expect("checked non-empty"));
                    cause.reasons.extend(spills.map(Reason::Die));
                    Err(cause)
                }
            }
            Err(mut cause) => {
                // Append, never replace: the body's own reason survives (L6).
                cause.reasons.extend(spills.into_iter().map(Reason::Die));
                Err(cause)
            }
        }
    }
}

/// Hands the fiber running this effect to the callback, then runs the effect
/// the callback builds. The fiber comes from the ambient `FiberTag`; asking
/// where no fiber exists is a defect, the crate's fail-closed answer to
/// missing context.
struct WithFiber<A: Send + 'static, E: Send + 'static, R: Requirement, F> {
    f: F,
    marker: PhantomData<fn() -> (A, E, R)>,
}

impl<A, E, R, F> ErasedStep<A, E> for WithFiber<A, E, R, F>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
    F: FnOnce(&crate::fiber::Fiber) -> Effect<A, E, R> + Send + 'static,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>> {
        let Self { f, .. } = *self;
        match scope.get_tag(<crate::fiber::FiberTag as crate::ServiceTag>::ID) {
            Some(any) => match any.downcast_ref::<crate::fiber::Fiber>() {
                Some(fiber) => f(fiber).run_sync_with(scope),
                None => Err(Cause::die(Defect::new("fiber tag holds a non-fiber value"))),
            },
            None => Err(Cause::die(Defect::new(
                "withFiber outside a fiber: run the effect through Ctx::spawn_effect or Runtime::spawn_effect",
            ))),
        }
    }
}

/// Like [`WithFiber`], but passes `None` outside a fiber instead of dying:
/// internal waits that are interruptible when they can be and still valid
/// when they run on a plain thread.
struct WithOptionalFiber<A: Send + 'static, E: Send + 'static, R: Requirement, F> {
    f: F,
    marker: PhantomData<fn() -> (A, E, R)>,
}

impl<A, E, R, F> ErasedStep<A, E> for WithOptionalFiber<A, E, R, F>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
    F: FnOnce(Option<&crate::fiber::Fiber>) -> Effect<A, E, R> + Send + 'static,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>> {
        let Self { f, .. } = *self;
        // Clone the fiber out of the owned tag value: a reference into `any`
        // cannot outlive the match arm.
        let fiber = match scope.get_tag(<crate::fiber::FiberTag as crate::ServiceTag>::ID) {
            Some(any) => any.downcast_ref::<crate::fiber::Fiber>().cloned(),
            None => None,
        };
        f(fiber.as_ref()).run_sync_with(scope)
    }
}

/// `Effect.forkChild` in Effect 4: fork the wrapped effect on a child of the
/// fiber running this one and hand its handle back without waiting. The
/// child inherits the parent's resolved services; its deferred start is the
/// Effect 4's default (a `yieldNow`, an await, or the parent's own completion
/// fires it).
/// `Effect.acquireUseRelease` as a step.
struct AcquireUseRelease<
    A: Send + 'static,
    B: Send + 'static,
    E: Send + 'static,
    R: Requirement,
    U,
    Rel,
> {
    acquire: Effect<A, E, R>,
    use_fn: U,
    release_fn: Rel,
    env: crate::service::Services,
    marker: PhantomData<fn() -> (A, B, E)>,
}

impl<A, B, E, R, U, Rel> ErasedStep<B, E> for AcquireUseRelease<A, B, E, R, U, Rel>
where
    A: Clone + Send + 'static,
    B: Send + 'static,
    E: PartialEq + std::fmt::Debug + Send + 'static,
    R: Requirement,
    U: FnOnce(A) -> Effect<B, E, R> + Send + 'static,
    Rel: FnOnce(A, &Exit<B, E>) -> Effect<(), E> + Send + 'static,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<B, Cause<E>> {
        let Self {
            acquire,
            use_fn,
            release_fn,
            env,
            ..
        } = *self;
        let services = crate::service::merged_services(scope, &env);
        let fiber = ambient_fiber(&services);

        // Acquire: masked in Effect 4, so an interrupt requested here waits for
        // it to finish.
        let resource = match &fiber {
            Some(fiber) => fiber.with_masked(|| acquire.run_sync_with(&services)),
            None => acquire.run_sync_with(&services),
        }?;

        // Between the phases the use is interruptible. An interrupt that landed
        // during the masked acquire ends the region here: no use, still a
        // release. A caller mask keeps it pending instead, so the check only
        // fires when nothing is masking at this point.
        if let Some(live) = &fiber
            && live.is_interrupted()
            && !live.is_masked()
        {
            let use_exit: Exit<B, E> = Exit::Failure(Cause::interrupt(Some(live.id())));
            let released =
                live.with_masked(|| release_fn(resource, &use_exit).run_sync_with(&services));
            return match released {
                Ok(()) => Err(Cause::interrupt(Some(live.id()))),
                Err(release) => Err(release
                    .combine(Cause::interrupt(Some(live.id())))
                    .elect_defects()),
            };
        }

        // Use: interruptible, and a panic is a defect the release can see.
        let used = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            use_fn(resource.clone()).run_sync_with(&services)
        }));
        let use_exit = match used {
            Ok(Ok(value)) => Exit::Success(value),
            Ok(Err(cause)) => Exit::Failure(cause),
            Err(payload) => Exit::Failure(Cause::die(crate::runtime::defect_from_panic(payload))),
        };
        // Release: masked in Effect 4, so it runs to completion after an
        // interrupt and is the last thing the region does.
        let released = match &fiber {
            Some(fiber) => {
                fiber.with_masked(|| release_fn(resource, &use_exit).run_sync_with(&services))
            }
            None => release_fn(resource, &use_exit).run_sync_with(&services),
        };
        match (use_exit, released) {
            (Exit::Success(value), Ok(())) => Ok(value),
            (Exit::Success(_), Err(release)) => Err(release),
            (Exit::Failure(used), Ok(())) => Err(used),
            // Effect 4's `combineFinalizerCause`: a failed release after a
            // failed use merges both and elects defects.
            (Exit::Failure(used), Err(release)) => Err(used.combine(release).elect_defects()),
        }
    }
}

/// Where a forked fiber is bound beyond its parent: nowhere, the ambient
/// scope `Effect::scoped` installed, or a scope the caller named.
enum ForkScopes {
    None,
    Ambient,
    Given(std::sync::Arc<crate::Scope>),
}

struct ForkChild<A: Send + 'static, E: Send + 'static, R: Requirement> {
    inner: Effect<A, E, R>,
    /// `true` for the child forms: the child dies with this fiber. `false` for
    /// the daemon (`forkDetach`), which outlives it.
    parented: bool,
    scopes: ForkScopes,
    opts: crate::ForkOpts,
    marker: PhantomData<fn() -> (A, E, R)>,
}

impl<A, E, R> ErasedStep<crate::fiber::FiberHandle<A, E>, E> for ForkChild<A, E, R>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
{
    fn run_erased(
        self: Box<Self>,
        scope: &crate::service::Services,
    ) -> Result<crate::fiber::FiberHandle<A, E>, Cause<E>> {
        let Self {
            inner,
            parented,
            scopes,
            opts,
            ..
        } = *self;
        let Some(fiber) = ambient_fiber(scope) else {
            return Err(Cause::die(Defect::new(
                "forkChild outside a fiber: run the effect through Ctx::spawn_effect or Runtime::spawn_effect",
            )));
        };
        let scopes = match scopes {
            ForkScopes::None => Vec::new(),
            ForkScopes::Given(bound) => vec![bound],
            // `Effect::scoped` is the only thing that installs the tag, so a
            // missing one means the fork ran outside a scope: a defect, not a
            // silent root binding.
            ForkScopes::Ambient => match ambient_scope(scope) {
                Some(bound) => vec![bound],
                None => {
                    return Err(Cause::die(Defect::new(
                        "forkScoped outside a scope: wrap the effect in Effect::scoped",
                    )));
                }
            },
        };
        Ok(fiber.fork_effect_bound(inner, Arc::clone(scope), parented, scopes, opts))
    }
}

/// `Effect.awaitAllChildren` in Effect 4: wait for the children forked by the
/// wrapped effect, then hand its outcome back.
///
/// "Forked by the wrapped effect" is a snapshot taken before the body runs.
/// A child that already existed belongs to an enclosing scope, not to this
/// effect, so it is never awaited.
///
/// The wait polls the fiber's flag, so an interrupt ends it at once, unless a
/// masked region holds the depth (Effect 4's uninterruptible await waits the
/// children out, then exits interrupted). A body failure is kept and the
/// interrupt is appended to it, never substituted for it (L6).
///
/// Ceiling: `FiberControl` stores each child's exit erased, so a child's
/// failure is not re-raised by the parent; Effect 4 does propagate it. No
/// test exercises that path.
struct AwaitAllChildren<A: Send + 'static, E: Send + 'static, R: Requirement> {
    inner: Effect<A, E, R>,
    marker: PhantomData<fn() -> (A, E, R)>,
}

impl<A, E, R> ErasedStep<A, E> for AwaitAllChildren<A, E, R>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>> {
        let Self { inner, .. } = *self;
        let Some(fiber) = ambient_fiber(scope) else {
            return Err(Cause::die(Defect::new(
                "awaitAllChildren outside a fiber: run the effect through Ctx::spawn_effect or Runtime::spawn_effect",
            )));
        };
        let before: HashSet<u64> = fiber.children_snapshot().iter().map(|c| c.id.0).collect();
        let out = inner.run_sync_with(scope);
        loop {
            // Deferred children only run once their latch fires, and the await
            // is where the parent first yields to them.
            fiber.drain_pending();
            let waiting = fiber
                .children_snapshot()
                .iter()
                .any(|c| !before.contains(&c.id.0) && !c.is_done());
            // The wait ends when the children finish or when an interrupt
            // lands. Either way the outcome goes back unchanged: the
            // interpreter's own poll is what turns a pending interrupt into
            // the fiber's exit, so a body failure keeps its reasons and gains
            // the interrupt there (L6).
            if !waiting || (fiber.is_interrupted() && !fiber.is_masked()) {
                return out;
            }
            // The parent's signal is notified by a child's `mark_done` and by
            // an interrupt request, so this parks until something changed.
            fiber.wait_change(&|| {
                !fiber
                    .children_snapshot()
                    .iter()
                    .any(|c| !before.contains(&c.id.0) && !c.is_done())
                    || (fiber.is_interrupted() && !fiber.is_masked())
            });
        }
    }
}

/// `Effect.uninterruptible` in Effect 4: raise the fiber's interruptibility
/// depth around the wrapped effect. A request made inside still records; only
/// delivery waits for the depth to fall back to zero.
struct Uninterruptible<A: Send + 'static, E: Send + 'static, R: Requirement> {
    inner: Effect<A, E, R>,
    marker: PhantomData<fn() -> ()>,
}

impl<A, E, R> ErasedStep<A, E> for Uninterruptible<A, E, R>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>> {
        let Self { inner, .. } = *self;
        // The depth rides on the fiber itself and is lowered by a drop guard,
        // so a panic inside the region still restores it on unwind.
        match ambient_fiber(scope) {
            Some(fiber) => fiber.with_masked(|| inner.run_sync_with(scope)),
            // No fiber (a bare `run_sync`): nothing can interrupt the run, so
            // the region already is uninterruptible.
            None => inner.run_sync_with(scope),
        }
    }
}

/// `Effect.zip(..., { concurrent: true })` as a step.
struct ZipConcurrent<A, B, E, RA, RB>
where
    A: Send + 'static,
    B: Send + 'static,
    E: Send + 'static,
    RA: Requirement,
    RB: Requirement,
{
    left: Effect<A, E, RA>,
    right: Effect<B, E, RB>,
    env: crate::service::Services,
    marker: PhantomData<fn() -> (A, B)>,
}

impl<A, B, E, RA, RB> ErasedStep<(A, B), E> for ZipConcurrent<A, B, E, RA, RB>
where
    A: Send + 'static,
    B: Send + 'static,
    E: Send + 'static,
    RA: Requirement,
    RB: Requirement,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<(A, B), Cause<E>> {
        let Self {
            left, right, env, ..
        } = *self;
        let services = crate::service::merged_services(scope, &env);
        let Some(fiber) = ambient_fiber(&services) else {
            return Err(Cause::die(Defect::new(
                "zip concurrent outside a fiber: run the effect through Ctx::spawn_effect or Runtime::spawn_effect",
            )));
        };
        enum Leg<A, B, E> {
            Left(Result<A, Cause<E>>),
            Right(Result<B, Cause<E>>),
        }
        let (tx, rx) = std::sync::mpsc::channel::<Leg<A, B, E>>();
        let tx_left = tx.clone();
        let left_handle = fiber.fork_child(
            move |c| {
                let ambient = c.services_with_fiber();
                let _ = tx_left.send(Leg::Left(left.run_sync_with(&ambient)));
                Exit::<(), std::convert::Infallible>::succeed(())
            },
            crate::ForkOpts::immediate(),
        );
        let right_handle = fiber.fork_child(
            move |c| {
                let ambient = c.services_with_fiber();
                let _ = tx.send(Leg::Right(right.run_sync_with(&ambient)));
                Exit::<(), std::convert::Infallible>::succeed(())
            },
            crate::ForkOpts::immediate(),
        );

        // First answer decides: a failure settles the pair and stops the
        // sibling; a success waits for the other leg's value.
        match rx.recv().expect("a zip leg always answers") {
            Leg::Left(Err(cause)) | Leg::Right(Err(cause)) => {
                left_handle.interrupt();
                right_handle.interrupt();
                let _ = left_handle.join();
                let _ = right_handle.join();
                Err(cause)
            }
            Leg::Left(Ok(a)) => match rx.recv().expect("the other zip leg answers") {
                Leg::Right(Ok(b)) => {
                    let _ = left_handle.join();
                    let _ = right_handle.join();
                    Ok((a, b))
                }
                Leg::Right(Err(cause)) => {
                    let _ = left_handle.join();
                    let _ = right_handle.join();
                    Err(cause)
                }
                Leg::Left(_) => unreachable!("the left leg answers once"),
            },
            Leg::Right(Ok(b)) => match rx.recv().expect("the other zip leg answers") {
                Leg::Left(Ok(a)) => {
                    let _ = left_handle.join();
                    let _ = right_handle.join();
                    Ok((a, b))
                }
                Leg::Left(Err(cause)) => {
                    let _ = left_handle.join();
                    let _ = right_handle.join();
                    Err(cause)
                }
                Leg::Right(_) => unreachable!("the right leg answers once"),
            },
        }
    }
}

/// `Effect.all` as a step: ordered fan-out over children of the running
/// fiber, fail-fast on the first failure, bounded by the caller's
/// [`Concurrency`](crate::Concurrency).
struct FanOut<A: Send + 'static, E: Send + 'static, R: Requirement> {
    effects: Vec<Effect<A, E, R>>,
    concurrency: crate::concurrency::Concurrency,
    env: crate::service::Services,
    marker: PhantomData<fn() -> (A, E, R)>,
}

impl<A, E, R> ErasedStep<Vec<A>, E> for FanOut<A, E, R>
where
    A: Send + 'static,
    E: std::fmt::Debug + PartialEq + Send + 'static,
    R: Requirement,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<Vec<A>, Cause<E>> {
        let Self {
            effects,
            concurrency,
            env,
            ..
        } = *self;
        let services = crate::service::merged_services(scope, &env);
        let Some(fiber) = ambient_fiber(&services) else {
            return Err(Cause::die(Defect::new(
                "Effect::all outside a fiber: run the effect on the fiber the managed or static edge provides",
            )));
        };
        let total = effects.len();
        if total == 0 {
            return Ok(Vec::new());
        }
        let bound = match concurrency {
            crate::concurrency::Concurrency::Sequential
            | crate::concurrency::Concurrency::Bounded(0) => 1,
            crate::concurrency::Concurrency::Bounded(n) => n.min(total).max(1),
            crate::concurrency::Concurrency::Unbounded => total,
        };

        // Lazy spawn: at most `bound` children are alive, so the peak in
        // flight respects the bound by construction (no semaphore).
        fn spawn_one<A: Send + 'static, E: Send + 'static, R: Requirement>(
            pending: &mut std::iter::Enumerate<std::vec::IntoIter<Effect<A, E, R>>>,
            live: &mut std::collections::HashMap<usize, crate::fiber::FiberHandle<A, E>>,
            fiber: &crate::Fiber,
            services: &crate::service::Services,
        ) {
            let Some((index, effect)) = pending.next() else {
                return;
            };
            let handle = fiber.fork_effect_bound(
                effect,
                Arc::clone(services),
                true,
                Vec::new(),
                crate::ForkOpts::immediate(),
            );
            live.insert(index, handle);
        }

        let mut pending = effects.into_iter().enumerate();
        let mut live: std::collections::HashMap<usize, crate::fiber::FiberHandle<A, E>> =
            std::collections::HashMap::new();
        let mut results: Vec<Option<A>> = (0..total).map(|_| None).collect();
        let mut finished = 0usize;
        for _ in 0..bound {
            spawn_one(&mut pending, &mut live, &fiber, &services);
        }

        loop {
            // A pending interrupt ends the wait at once, except inside an
            // uninterruptible region, which waits the children out.
            if fiber.is_interrupted() && !fiber.is_masked() {
                for handle in live.values() {
                    handle.interrupt_unsafe();
                }
                for (_, handle) in live.drain() {
                    let _ = handle.join();
                }
                return Err(Cause::interrupt(Some(fiber.id())));
            }
            if finished == total {
                break;
            }
            let mut done: Vec<usize> = live
                .iter()
                .filter(|(_, handle)| handle.is_done())
                .map(|(index, _)| *index)
                .collect();
            // Children that ended in the same turn are read in input order,
            // so which one's failure comes first does not depend on hashing.
            done.sort_unstable();
            if done.is_empty() {
                // Child completion and an interrupt both notify this signal,
                // so this parks until the next answer, not a poll tick.
                fiber.wait_change(&|| {
                    live.values().any(|handle| handle.is_done())
                        || (fiber.is_interrupted() && !fiber.is_masked())
                });
                continue;
            }
            for index in done {
                let Some(handle) = live.remove(&index) else {
                    continue;
                };
                finished += 1;
                match handle.join() {
                    Exit::Success(value) => {
                        results[index] = Some(value);
                        // No replacement once the parent is interrupted: the
                        // next loop turn stops the remaining children.
                        if !(fiber.is_interrupted() && !fiber.is_masked()) {
                            spawn_one(&mut pending, &mut live, &fiber, &services);
                        }
                    }
                    Exit::Failure(cause) => {
                        // Fail fast: stop every live sibling and wait for
                        // their releases. A sibling that still fails while it
                        // stops joins the cause (Effect 4's fan-out keeps its
                        // failures, not the interrupt it was sent).
                        for handle in live.values() {
                            handle.interrupt_unsafe();
                        }
                        let mut siblings: Vec<_> = live.drain().collect();
                        siblings.sort_unstable_by_key(|(index, _)| *index);
                        let cause = siblings.into_iter().fold(cause, |cause, (_, handle)| {
                            match handle.join() {
                                Exit::Failure(sibling) => cause.absorb_sibling(sibling),
                                Exit::Success(_) => cause,
                            }
                        });
                        return Err(cause);
                    }
                }
            }
        }
        Ok(results
            .into_iter()
            .map(|value| value.expect("every fan-out child answered"))
            .collect())
    }
}

/// `Effect.race` / `Effect.raceFirst` as a step.
///
/// Both legs run on children of the running fiber and the loser is interrupted
/// and joined before this returns, so a losing release finishes first — the
/// same bargain [`zip_concurrent`](Effect::zip_concurrent) strikes. The two
/// policies differ only in what counts as a settlement: `race` waits for a
/// success (failures are remembered, and two of them are concatenated),
/// `raceFirst` takes the first exit either way.
struct Race<A: Send + 'static, E: Send + 'static, R: Requirement> {
    left: Effect<A, E, R>,
    right: Effect<A, E, R>,
    first_settles: bool,
    env: crate::service::Services,
    marker: PhantomData<fn() -> (A, E)>,
}

/// Interrupt both legs and join whatever is left of them. A handle already
/// taken has had its exit read, so it is skipped.
fn stop_legs<A: Send + 'static, E: Send + 'static>(
    left: &mut Option<crate::fiber::FiberHandle<A, E>>,
    right: &mut Option<crate::fiber::FiberHandle<A, E>>,
) {
    for handle in [left.as_ref(), right.as_ref()].into_iter().flatten() {
        handle.interrupt_unsafe();
    }
    for handle in [left.take(), right.take()].into_iter().flatten() {
        let _ = handle.join();
    }
}

impl<A, E, R> ErasedStep<A, E> for Race<A, E, R>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>> {
        let Self {
            left,
            right,
            first_settles,
            env,
            ..
        } = *self;
        let services = crate::service::merged_services(scope, &env);
        let Some(fiber) = ambient_fiber(&services) else {
            return Err(Cause::die(Defect::new(
                "race outside a fiber: run the effect through Ctx::spawn_effect or Runtime::spawn_effect",
            )));
        };
        let mut left_handle = Some(fiber.fork_child(
            move |c| {
                let ambient = c.services_with_fiber();
                match left.run_sync_with(&ambient) {
                    Ok(value) => Exit::Success(value),
                    Err(cause) => Exit::Failure(cause),
                }
            },
            crate::ForkOpts::immediate(),
        ));
        let mut right_handle = Some(fiber.fork_child(
            move |c| {
                let ambient = c.services_with_fiber();
                match right.run_sync_with(&ambient) {
                    Ok(value) => Exit::Success(value),
                    Err(cause) => Exit::Failure(cause),
                }
            },
            crate::ForkOpts::immediate(),
        ));
        let mut left_cause: Option<Cause<E>> = None;
        let mut right_cause: Option<Cause<E>> = None;
        loop {
            for take_left in [true, false] {
                let handle = if take_left {
                    &left_handle
                } else {
                    &right_handle
                };
                if !handle.as_ref().is_some_and(|handle| handle.is_done()) {
                    continue;
                }
                let handle = if take_left {
                    left_handle.take()
                } else {
                    right_handle.take()
                };
                let Some(handle) = handle else { continue };
                match handle.join() {
                    Exit::Success(value) => {
                        stop_legs(&mut left_handle, &mut right_handle);
                        return Ok(value);
                    }
                    Exit::Failure(cause) => {
                        if first_settles {
                            stop_legs(&mut left_handle, &mut right_handle);
                            return Err(cause);
                        }
                        if take_left {
                            left_cause = Some(cause);
                        } else {
                            right_cause = Some(cause);
                        }
                    }
                }
            }
            if left_cause.is_some() && right_cause.is_some() {
                let mut cause = left_cause.take().expect("checked");
                cause
                    .reasons
                    .extend(right_cause.take().expect("checked").reasons);
                return Err(cause);
            }
            if fiber.is_interrupted() && !fiber.is_masked() {
                stop_legs(&mut left_handle, &mut right_handle);
                return Err(Cause::interrupt(Some(fiber.id())));
            }
            fiber.wait_change(&|| {
                left_handle.as_ref().is_some_and(|handle| handle.is_done())
                    || right_handle.as_ref().is_some_and(|handle| handle.is_done())
                    || (fiber.is_interrupted() && !fiber.is_masked())
            });
        }
    }
}

/// The clock in scope, or the wall clock when nothing provided one.
/// The ambient clock a run observes, with the wall clock as the fallback.
///
/// Not gated on `tokio`: the tracer reads span timestamps from it, and a
/// span exists with or without the runtime feature. Only the tag ID is
/// consulted; `provide` is the one way a test clock arrives here.
pub(crate) fn ambient_clock(
    scope: &crate::service::Services,
) -> std::sync::Arc<dyn crate::ClockImpl> {
    use crate::ServiceTag;
    scope
        .get_tag(<crate::time::Clock as ServiceTag>::ID)
        .and_then(|any| {
            any.downcast_ref::<std::sync::Arc<dyn crate::ClockImpl>>()
                .cloned()
        })
        .unwrap_or_else(|| {
            std::sync::Arc::new(crate::time::SystemClock) as std::sync::Arc<dyn crate::ClockImpl>
        })
}

/// Race an effect against the clock's deadline. `Ok(Some(value))` when the
/// effect finished first, `Ok(None)` when the deadline won, and the effect's
/// own cause when it failed. The loser is interrupted and joined before this
/// returns, so its finalizers have run by the time the caller sees the answer.
fn race_deadline<A, E, R>(
    inner: Effect<A, E, R>,
    duration: crate::Duration,
    services: &crate::service::Services,
) -> Result<Option<A>, Cause<E>>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
{
    // A value-level source is ready when the race starts, and Effect 4's race
    // gives a ready source the tie against a zero-duration deadline (row 1864).
    // Reading that off the step rather than polling for it keeps the answer
    // deterministic under load. `Sync` is deliberately not in this set: a thunk
    // may block, and a blocking body must still lose to its deadline.
    if matches!(inner.step, Step::Succeed(_) | Step::Fail(_)) {
        return inner.run_sync_with(services).map(Some);
    }
    let Some(fiber) = ambient_fiber(services) else {
        return Err(Cause::die(Defect::new(
            "timeout outside a fiber: run the effect through Ctx::spawn_effect or Runtime::spawn_effect",
        )));
    };
    let clock = ambient_clock(services);
    let deadline = clock.now_millis().saturating_add(duration.as_millis());
    let child = fiber.fork_child(
        move |c| {
            let ambient = c.services_with_fiber();
            match inner.run_sync_with(&ambient) {
                Ok(value) => Exit::Success(value),
                Err(cause) => Exit::Failure(cause),
            }
        },
        crate::ForkOpts::immediate(),
    );
    loop {
        // The deadline is read before the child's completion, not after: once
        // the timeout has fired the source has lost, and a source that lands a
        // moment later must not win the answer (row 1878). A source that is
        // already done is handled by the ready-step check above.
        if clock.now_millis() >= deadline {
            child.interrupt();
            let _ = child.join();
            return Ok(None);
        }
        if child.is_done() {
            return match child.join() {
                Exit::Success(value) => Ok(Some(value)),
                Exit::Failure(cause) => Err(cause),
            };
        }
        if fiber.is_interrupted() && !fiber.is_masked() {
            child.interrupt();
            let _ = child.join();
            return Err(Cause::interrupt(Some(fiber.id())));
        }
        // Child completion and interruption wake the signal at once; the
        // timeout is only the clock deadline's tick, because `ClockImpl` has
        // no notification channel of its own.
        let remaining = deadline.saturating_sub(clock.now_millis());
        let tick = std::time::Duration::from_millis(
            remaining.min(crate::COOPERATIVE_QUANTUM.as_millis() as u64),
        );
        fiber.wait_change_timeout(tick, &|| {
            child.is_done() || (fiber.is_interrupted() && !fiber.is_masked())
        });
    }
}

/// `Effect.timeoutOption` as a step.
struct TimeoutOption<A: Send + 'static, E: Send + 'static, R: Requirement> {
    inner: Effect<A, E, R>,
    duration: crate::Duration,
    env: crate::service::Services,
    marker: PhantomData<fn() -> (A, E)>,
}

impl<A, E, R> ErasedStep<Option<A>, E> for TimeoutOption<A, E, R>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
{
    fn run_erased(
        self: Box<Self>,
        scope: &crate::service::Services,
    ) -> Result<Option<A>, Cause<E>> {
        let Self {
            inner,
            duration,
            env,
            ..
        } = *self;
        let services = crate::service::merged_services(scope, &env);
        race_deadline(inner, duration, &services)
    }
}

/// `Effect.timeoutOrElse` as a step.
struct TimeoutOrElse<A: Send + 'static, E: Send + 'static, R: Requirement> {
    inner: Effect<A, E, R>,
    duration: crate::Duration,
    fallback: Effect<A, E, R>,
    env: crate::service::Services,
    marker: PhantomData<fn() -> (A, E)>,
}

impl<A, E, R> ErasedStep<A, E> for TimeoutOrElse<A, E, R>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>> {
        let Self {
            inner,
            duration,
            fallback,
            env,
            ..
        } = *self;
        let services = crate::service::merged_services(scope, &env);
        match race_deadline(inner, duration, &services) {
            Ok(Some(value)) => Ok(value),
            Ok(None) => {
                let Some(fiber) = ambient_fiber(&services) else {
                    return Err(Cause::die(Defect::new(
                        "timeoutOrElse outside a fiber: run the effect through Ctx::spawn_effect or Runtime::spawn_effect",
                    )));
                };
                // The fallback runs on a child of the deadline's fiber, so an
                // interrupt that arrives while it is pending reaches it: the
                // row's "external interruption stops a pending fallback".
                let child = fiber.fork_child(
                    move |c| {
                        let ambient = c.services_with_fiber();
                        match fallback.run_sync_with(&ambient) {
                            Ok(value) => Exit::Success(value),
                            Err(cause) => Exit::Failure(cause),
                        }
                    },
                    crate::ForkOpts::immediate(),
                );
                loop {
                    if child.is_done() {
                        return match child.join() {
                            Exit::Success(value) => Ok(value),
                            Exit::Failure(cause) => Err(cause),
                        };
                    }
                    if fiber.is_interrupted() && !fiber.is_masked() {
                        child.interrupt();
                        let _ = child.join();
                        return Err(Cause::interrupt(Some(fiber.id())));
                    }
                    fiber.wait_change(&|| {
                        child.is_done() || (fiber.is_interrupted() && !fiber.is_masked())
                    });
                }
            }
            Err(cause) => Err(cause),
        }
    }
}

/// `Effect.forever` as a step: rebuild and run until a run fails, with the
/// repeat boundary as the interrupt delivery point.
struct Forever<A: Send + 'static, E: Send + 'static, R: Requirement, F> {
    build: F,
    env: crate::service::Services,
    marker: PhantomData<fn() -> (A, E, R)>,
}

impl<A, E, R, F> ErasedStep<A, E> for Forever<A, E, R, F>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
    F: FnMut() -> Effect<A, E, R> + Send + 'static,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>> {
        let Self { mut build, env, .. } = *self;
        let services = crate::service::merged_services(scope, &env);
        loop {
            if let Some(fiber) = ambient_fiber(&services)
                && fiber.is_interrupted()
                && !fiber.is_masked()
            {
                return Err(Cause::interrupt(Some(fiber.id())));
            }
            match build().run_sync_with(&services) {
                Ok(_) => continue,
                Err(cause) => return Err(cause),
            }
        }
    }
}

/// `Effect.sleep` as a step: park on the ambient clock until the deadline or
/// an interrupt, whichever lands first.
///
/// The interrupt check is mask-aware. A park that only read the flag would end
/// the moment an interrupt was requested, so regions masked with
/// `uninterruptible` would be interruptible at every sleep and only
/// "uninterruptible" between steps. Here the deadline wins inside a mask and
/// the pending interrupt is delivered once the region ends.
struct Sleep {
    duration: crate::Duration,
}

/// Generic in `E` so a sleep fits any effect's error channel: its only failure
/// is interruption, which carries no typed error of its own.
impl<E: Send + 'static> ErasedStep<(), E> for Sleep {
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<(), Cause<E>> {
        let Self { duration } = *self;
        sleep_on_ambient_clock(scope, duration)
    }
}

/// Park on the clock in scope for `duration`, answering an interrupt cause
/// when the fiber is interrupted outside a masked region first.
///
/// `Effect.sleep` and the schedule drivers (`retry`, `repeat`) share this, so
/// a provided `TestClock` drives their waits as it does in Effect 4, where
/// both go through `Clock.sleep`.
pub(crate) fn sleep_on_ambient_clock<E: Send + 'static>(
    scope: &crate::service::Services,
    duration: crate::Duration,
) -> Result<(), Cause<E>> {
    {
        let clock = ambient_clock(scope);
        let fiber = ambient_fiber(scope);
        let outcome = match &fiber {
            Some(fiber) => clock.sleep(duration, &|| fiber.is_interrupted() && !fiber.is_masked()),
            // No fiber: nothing can request an interrupt, so the park is the
            // whole answer.
            None => clock.sleep(duration, &|| false),
        };
        match outcome {
            crate::time::SleepOutcome::Elapsed => Ok(()),
            crate::time::SleepOutcome::Interrupted => {
                Err(Cause::interrupt(fiber.as_ref().map(|fiber| fiber.id())))
            }
        }
    }
}

/// The handle `Effect::uninterruptible_mask` gives its callback: `restore` at
/// Effect 4. Copy so a callback can use it in more than one arm.
#[derive(Clone, Copy, Debug)]
pub struct Restore;

impl Restore {
    /// Run `effect` interruptible inside the masked region.
    pub fn apply<A, E, R>(self, effect: Effect<A, E, R>) -> Effect<A, E, R>
    where
        A: Send + 'static,
        E: Send + 'static,
        R: Requirement,
    {
        effect.interruptible()
    }
}

/// `Effect.interruptible` in Effect 4: lower the fiber's interruptibility depth
/// by one (never below zero) around the wrapped effect. This is the `restore`
/// half of `uninterruptibleMask`: inside an uninterruptible region it puts the
/// wrapped effect back in reach of an interrupt, and the depth comes back on
/// the way out.
struct Interruptible<A: Send + 'static, E: Send + 'static, R: Requirement> {
    inner: Effect<A, E, R>,
    marker: PhantomData<fn() -> ()>,
}

impl<A, E, R> ErasedStep<A, E> for Interruptible<A, E, R>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>> {
        let Self { inner, .. } = *self;
        match ambient_fiber(scope) {
            Some(fiber) => fiber.with_unmasked(|| inner.run_sync_with(scope)),
            // No fiber (a bare `run_sync`): there is no depth to lower and no
            // request can arrive, so the region already is interruptible.
            None => inner.run_sync_with(scope),
        }
    }
}

/// Ambient-value reader: innermost override (if any) to a value. Total by
/// construction: the default fills a missing entry.
pub(crate) type RefFn<A> =
    Box<dyn Fn(Option<std::sync::Arc<dyn Any + Send + Sync>>) -> A + Send + Sync>;

/// The private description language. Users never name this type.
pub(crate) enum Step<A, E> {
    Succeed(A),
    Fail(Cause<E>),
    Sync(Box<dyn FnOnce() -> A + Send>),
    Suspend(Box<dyn ErasedStep<A, E> + Send>),
    /// Resolve a service tag from the provisioned environment at
    /// interpretation. Unreachable when types check: `provide` is the only
    /// way to satisfy the `R` channel, so a missing entry becomes `Die`.
    /// `read` is monomorphized at `use_service`: downcast the shared value
    /// plus clone. It takes the `Arc` by value so no reference coercion
    /// stands between the map and the downcast.
    Use {
        id: &'static str,
        read: fn(std::sync::Arc<dyn Any + Send + Sync>) -> Option<A>,
    },
    /// Resolve an ambient [`Reference`](crate::Reference): the innermost
    /// override, else the default. Total: a missing entry is the default,
    /// never a failure.
    ReadRef {
        id: &'static str,
        apply: RefFn<A>,
    },
}

/// An effect: a lazy description of work producing `A`, failing with typed
/// `E`, needing environment `R`. Building or dropping one runs nothing.
///
/// Dropping an unused description warns, because a description that is
/// never run is work the programmer meant to happen and did not.
#[must_use = "an unused Effect is a description nobody runs; run it or store it"]
pub struct Effect<A: Send + 'static, E: Send + 'static, R: Requirement = ()> {
    pub(crate) step: Step<A, E>,
    pub(crate) services: crate::service::Services,
    pub(crate) marker: PhantomData<R>,
}

/// `Effect.sleep` lives on a concrete `Self` so the `Clock` requirement shows
/// up in its return type: a `Self` generic over `R` could not answer with a
/// different `R`, and the call site would be one inference hole.
impl<E: Send + 'static> Effect<(), E, crate::service::Cons<crate::time::Clock, ()>> {
    /// `Effect.sleep` in Effect 4: park until the ambient clock's deadline
    /// passes, or until an interrupt arrives outside a masked region.
    ///
    /// The `Clock` requirement mirrors `timeoutOption`: a caller that provided
    /// a `TestClock` parks on that one, and with nothing provided the run falls
    /// back to the wall clock.
    pub fn sleep(duration: crate::Duration) -> Self {
        Effect {
            step: Step::Suspend(Box::new(Sleep { duration })),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }
}

/// The resume handle `Effect::callback` hands its registration closure.
///
/// Clonable, so the completion can live on another thread. Completing twice is
/// harmless: the first answer is the one the effect keeps, which is Effect 4's
/// `resume` contract. A completion that arrives after the fiber was interrupted
/// is ignored, because the effect already answered.
pub struct Resume<A: Send + 'static, E: Send + 'static> {
    slot: Arc<(std::sync::Mutex<Option<Exit<A, E>>>, std::sync::Condvar)>,
}

impl<A: Send + 'static, E: Send + 'static> Clone for Resume<A, E> {
    fn clone(&self) -> Self {
        Self {
            slot: Arc::clone(&self.slot),
        }
    }
}

impl<A: Send + 'static, E: Send + 'static> Resume<A, E> {
    /// Answer the callback with a whole exit: success or failure.
    pub fn complete(&self, exit: Exit<A, E>) {
        let (lock, cvar) = &*self.slot;
        let mut slot = lock.lock().unwrap();
        if slot.is_none() {
            *slot = Some(exit);
            cvar.notify_all();
        }
    }

    /// Answer with a value: the common case.
    pub fn succeed(&self, value: A) {
        self.complete(Exit::Success(value));
    }

    /// Answer with a failure.
    pub fn fail(&self, cause: Cause<E>) {
        self.complete(Exit::Failure(cause));
    }
}

/// Run an `onExit`-family callback, answering the defect when it panicked.
///
/// The callback is taken exactly once (the slot is `None` afterwards). A
/// panic here is the crate's spelling of Effect 4's `throw` inside a finalizer:
/// a defect that rides beside the body's own reasons instead of unwinding
/// past the caller's `exit()`.
fn run_finalizer<A, E, F>(
    slot: &std::sync::Arc<std::sync::Mutex<Option<F>>>,
    exit: &Exit<A, E>,
) -> Option<Defect>
where
    A: Send + 'static,
    E: Send + 'static,
    F: FnOnce(&Exit<A, E>) + Send + 'static,
{
    let callback = slot.lock().ok()?.take()?;
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(exit))) {
        Ok(()) => None,
        Err(payload) => Some(crate::runtime::defect_from_panic(payload)),
    }
}

/// `Effect.callback` as a step: register, then park until the registration
/// answers or the fiber is interrupted.
///
/// The interrupt check is what ends the park: an answer may never come, and the
/// fiber still has to stop. Checking it before the parked answer means an
/// interrupt already requested is not overtaken by an answer arriving in the
/// same turn of the loop. Either way the interpreter's own boundary turns a
/// success that lands after an interrupt into the interrupt exit, so the fleet
/// outcomes are the ones the row asserts.
struct Callback<A: Send + 'static, E: Send + 'static, F> {
    register: F,
    marker: PhantomData<fn() -> (A, E)>,
}

impl<A, E, F> ErasedStep<A, E> for Callback<A, E, F>
where
    A: Send + 'static,
    E: Send + 'static,
    F: FnOnce(Resume<A, E>) + Send + 'static,
{
    fn run_erased(self: Box<Self>, scope: &crate::service::Services) -> Result<A, Cause<E>> {
        let Self { register, .. } = *self;
        let slot = Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new()));
        let fiber = ambient_fiber(scope);
        register(Resume {
            slot: Arc::clone(&slot),
        });
        // An interrupt request notifies this latch directly, so the wait does
        // not need a poll. Outside a fiber there is nothing to subscribe to,
        // and the bounded wait keeps that standalone case alive.
        let hook = crate::fiber::subscribe_current_interrupt({
            let slot = Arc::clone(&slot);
            move || {
                let (lock, cvar) = &*slot;
                let _guard = lock.lock().unwrap();
                cvar.notify_all();
            }
        });
        let (lock, cvar) = &*slot;
        let mut parked = lock.lock().unwrap();
        loop {
            if let Some(fiber) = &fiber
                && fiber.is_interrupted()
                && !fiber.is_masked()
            {
                return Err(Cause::interrupt(Some(fiber.id())));
            }
            if let Some(exit) = parked.take() {
                return match exit {
                    Exit::Success(value) => Ok(value),
                    Exit::Failure(cause) => Err(cause),
                };
            }
            parked = if hook.is_some() {
                cvar.wait(parked).unwrap()
            } else {
                cvar.wait_timeout(parked, crate::COOPERATIVE_QUANTUM)
                    .unwrap()
                    .0
            };
        }
    }
}

/// `Effect.callback` lives on a concrete `Self`: like `sleep`, it is a
/// constructor, not a transformation of an existing effect.
impl<A: Send + 'static, E: Send + 'static> Effect<A, E, ()> {
    /// `Effect.callback` in Effect 4: hand the registration a [`Resume`] and
    /// park until it answers or the fiber is interrupted.
    ///
    /// Ceiling: Effect 4's registration may return an effect that runs when the
    /// fiber is interrupted (its `onInterrupt` cleanup); here the registration
    /// returns nothing, so a cleanup is the caller's `.on_interrupt(...)`.
    pub fn callback<F>(register: F) -> Self
    where
        F: FnOnce(Resume<A, E>) + Send + 'static,
    {
        Effect {
            step: Step::Suspend(Box::new(Callback {
                register,
                marker: PhantomData,
            })),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }
}

impl<A: Send + 'static, E: Send + 'static, R: Requirement> Effect<A, E, R> {
    /// An effect that succeeds immediately with `value`. Runs nothing until
    /// interpreted.
    pub fn succeed(value: A) -> Self {
        Self {
            step: Step::Succeed(value),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// An effect that fails immediately with a typed error.
    pub fn fail(error: E) -> Self {
        Self {
            step: Step::Fail(Cause::fail(error)),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// `Effect.failSync`: build the typed error when the effect runs, not when
    /// it is described. A failure is still a failure, so `catch` sees it.
    pub fn fail_sync<F>(build: F) -> Self
    where
        F: FnOnce() -> E + Send + 'static,
    {
        Effect::suspend(move || Effect::fail(build()))
    }

    /// An effect that dies immediately with a defect. Never a typed error.
    pub fn die(defect: Defect) -> Self {
        Self {
            step: Step::Fail(Cause::die(defect)),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// An effect interrupted before doing anything. Never success, never a
    /// typed error: interruption is not failure.
    pub fn interrupt() -> Self {
        Self {
            step: Step::Fail(Cause::interrupt(None)),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// Rebuild from a cause without interpreting it. Crate-private: only the
    /// `catch` family and the layer memo pass causes through.
    pub(crate) fn fail_with(cause: Cause<E>) -> Self {
        Self {
            step: Step::Fail(cause),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// `Effect.fromOption` in Effect 4: `Some` succeeds, `None` fails with the
    /// supplied error. Effect 4 defaults to `NoSuchElementError`; this crate
    /// takes the error builder explicitly, so no invented type stands in.
    pub fn from_option<F>(option: std::option::Option<A>, on_none: F) -> Self
    where
        F: FnOnce() -> E,
    {
        match option {
            std::option::Option::Some(value) => Effect::succeed(value),
            std::option::Option::None => Effect::fail(on_none()),
        }
    }

    /// `Effect.fromResult` in Effect 4: `Ok` succeeds, `Err` fails with its
    /// error. The typed error channel only; defects never enter here.
    pub fn from_result(result: std::result::Result<A, E>) -> Self {
        match result {
            std::result::Result::Ok(value) => Effect::succeed(value),
            std::result::Result::Err(error) => Effect::fail(error),
        }
    }

    /// `Effect.transposeOption` in Effect 4: `Some(effect)` maps the success
    /// into `Some`, `None` succeeds with `None`. The inner effect is not run
    /// until interpreted, like every description.
    pub fn transpose_option(
        option: std::option::Option<Self>,
    ) -> Effect<std::option::Option<A>, E, R> {
        match option {
            std::option::Option::Some(effect) => effect.map(std::option::Option::Some),
            std::option::Option::None => Effect::succeed(std::option::Option::None),
        }
    }

    /// `Effect.filter` in Effect 4: keep the iterable's elements the
    /// predicate accepts, in iteration order. Lazy like every description:
    /// the predicate runs at interpretation, not at construction.
    pub fn filter<I, P>(elements: I, mut predicate: P) -> Effect<Vec<A>, std::convert::Infallible>
    where
        I: IntoIterator<Item = A> + Send + 'static,
        P: FnMut(&A) -> bool + Send + 'static,
    {
        Effect::sync(move || elements.into_iter().filter(|a| predicate(a)).collect())
    }

    /// `Effect.filterMap` in Effect 4: Effect 4's `Filter` shape, a `Result`
    /// selector. `Ok` keeps the mapped value, `Err` drops the element.
    pub fn filter_map<B, X, I, S>(
        elements: I,
        mut selector: S,
    ) -> Effect<Vec<B>, std::convert::Infallible>
    where
        B: Send + 'static,
        I: IntoIterator<Item = A> + Send + 'static,
        S: FnMut(A) -> std::result::Result<B, X> + Send + 'static,
    {
        Effect::sync(move || {
            elements
                .into_iter()
                .filter_map(|a| selector(a).ok())
                .collect()
        })
    }

    /// `Effect.firstSuccessOf` in Effect 4: try each effect in order, take
    /// the first success, and fall through to the next on a clean typed
    /// failure (defects and interrupts pass through, as in `catch`). All
    /// effects failing leaves the last failure; an empty collection is a
    /// defect, matching Effect 4's message.
    pub fn first_success_of(effects: Vec<Self>) -> Self
    where
        E: std::fmt::Debug,
    {
        let mut rest = effects.into_iter().rev();
        let Some(mut succeed_with) = rest.next() else {
            return Effect::die(Defect::new("Received an empty collection of effects"));
        };
        for effect in rest {
            succeed_with = effect.catch(move |_| succeed_with);
        }
        succeed_with
    }

    /// `Effect.onError` in Effect 4: run `finalizer` when the effect fails for
    /// any reason (a typed failure, a defect or an interrupt), then pass the
    /// cause through unchanged. Effect 4 builds it on `onExit` with
    /// `exitFilterCause`, so every failure exit fires it; a success does not.
    pub fn on_error<F>(self, finalizer: F) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        self.fold_e(Effect::succeed, move |cause| {
            finalizer();
            Effect::fail_with(cause)
        })
    }

    /// `Effect.ensuring` in Effect 4: run `finalizer` on every exit —
    /// success, typed failure, defect, and interrupt — then pass the exit
    /// through unchanged. Deliberately simple: the finalizer is a plain
    /// side effect, not an effect, so its own failure cannot append to the
    /// cause (L6's append rule needs a merging error channel this crate does
    /// not express). The rows this covers finalize with `Effect.sync`.
    pub fn ensuring<F>(self, finalizer: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        let fin = Arc::new(finalizer);
        self.fold_e(
            {
                let fin = Arc::clone(&fin);
                move |value| {
                    fin();
                    Effect::succeed(value)
                }
            },
            {
                let fin = Arc::clone(&fin);
                move |cause| {
                    fin();
                    Effect::fail_with(cause)
                }
            },
        )
    }

    /// `Effect.scoped` in Effect 4: run `self` in a fresh [`Scope`], close that
    /// scope when the run ends (success, typed failure, defect, or interrupt),
    /// and strip the scope tag from the requirements. The body reaches the
    /// fresh scope with `use_service::<ScopeTag>()`.
    ///
    /// Rust substitution for Effect 4's `Exclude<R, Scope>`: the tag is the
    /// head of `R`, so the requirement tuple is ordered by provision, as
    /// everywhere else in this crate.
    ///
    /// Two differences from Effect 4 worth naming. Effect 4 hands the exit to
    /// the close so a finalizer can inspect it; [`Scope`] finalizers here are
    /// exit-blind by construction. And interruption is cooperative here: the
    /// Effect 4's `scoped` closes on an interrupt delivered mid-body, while this
    /// one closes as soon as the body's steps return the interrupt as a
    /// cause. A fiber interrupted while its effect is in flight reaches
    /// [`Ctx::add_finalizer`](crate::Ctx::add_finalizer) instead.
    pub fn scoped<Rest>(self) -> Effect<A, E, Rest>
    where
        R: Provide<crate::scope::ScopeTag, Rest>,
        Rest: Requirement,
    {
        let env = Arc::clone(&self.services);
        Effect::suspend_op(
            Scoped {
                inner: self,
                env: Arc::clone(&env),
            },
            env,
        )
    }

    /// `Effect.withFiber` in Effect 4: hand the fiber currently running this
    /// effect to `f`, and run the effect `f` builds in the same environment.
    /// Effect 4's callback receives the fiber object; here it receives a
    /// [`Fiber`](crate::Fiber) handle (identity and the interrupt flag),
    /// because this crate keeps no mutable per-fiber context for Effect 4's
    /// `fiber.context`.
    ///
    /// Where the fiber comes from: every runtime edge runs the effect on a
    /// fiber ([`Runtime::run`](crate::Runtime::run) included), and the spawn
    /// seams ([`Ctx::spawn_effect`](crate::Ctx::spawn_effect),
    /// [`Runtime::spawn_effect`](crate::Runtime::spawn_effect)) do too. Only a
    /// direct `run_sync` has none, and asking there is a defect rather than a
    /// silent stand-in. Nested `with_fiber` sees the same fiber.
    pub fn with_fiber<F>(f: F) -> Self
    where
        F: FnOnce(&crate::fiber::Fiber) -> Effect<A, E, R> + Send + 'static,
    {
        Effect {
            step: Step::Suspend(Box::new(WithFiber {
                f,
                marker: PhantomData,
            })),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// Like [`with_fiber`](Self::with_fiber), but runs the callback with
    /// `None` outside a fiber instead of failing.
    pub(crate) fn with_optional_fiber<F>(f: F) -> Self
    where
        F: FnOnce(Option<&crate::fiber::Fiber>) -> Effect<A, E, R> + Send + 'static,
    {
        Effect {
            step: Step::Suspend(Box::new(WithOptionalFiber {
                f,
                marker: PhantomData,
            })),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// `Effect.forkChild` in Effect 4: run this effect on a child fiber of the
    /// one executing the current effect, and hand back its handle at once.
    /// The child is deferred, as Effect 4's default is: it starts when the
    /// parent next yields (a join, an interrupt, an `await_all_children`, or
    /// the parent's own completion). It dies with the parent.
    ///
    /// Outside a fiber there is nothing to fork from, so asking is a defect.
    pub fn fork_child(self) -> Effect<crate::fiber::FiberHandle<A, E>, E, R> {
        self.fork_with(true, ForkScopes::None, crate::ForkOpts::deferred())
    }

    /// `Effect.forkChild({ startImmediately: true })`: the child is eligible
    /// to run before the parent's next yield, which is what lets an interrupt
    /// the parent receives find the child already running (and run its
    /// finalizers).
    pub fn fork_child_immediate(self) -> Effect<crate::fiber::FiberHandle<A, E>, E, R> {
        self.fork_with(true, ForkScopes::None, crate::ForkOpts::immediate())
    }

    /// `Effect.forkDetach` in Effect 4: a daemon child. It starts at once, it
    /// does not die with this fiber, and this fiber's completion does not wait
    /// for it.
    pub fn fork_detach(self) -> Effect<crate::fiber::FiberHandle<A, E>, E, R> {
        self.fork_with(false, ForkScopes::None, crate::ForkOpts::immediate())
    }

    /// `Effect.forkIn(scope)` in Effect 4: a child bound to `scope`, so closing
    /// the scope interrupts it and runs its finalizers.
    pub fn fork_in(
        self,
        scope: std::sync::Arc<crate::Scope>,
    ) -> Effect<crate::fiber::FiberHandle<A, E>, E, R> {
        self.fork_with(true, ForkScopes::Given(scope), crate::ForkOpts::immediate())
    }

    /// `Effect.forkScoped` in Effect 4: a child bound to the ambient scope.
    ///
    /// The scope comes from `Effect::scoped`, which is the only thing that
    /// installs [`ScopeTag`](crate::scope::ScopeTag); Effect 4's `Scope.provide`
    /// is that wrap here, since this crate has no ambient service layer to
    /// provide a scope into.
    pub fn fork_scoped(
        self,
    ) -> Effect<crate::fiber::FiberHandle<A, E>, E, crate::service::Cons<crate::scope::ScopeTag, R>>
    {
        Effect {
            step: Step::Suspend(Box::new(ForkChild {
                inner: self,
                parented: true,
                scopes: ForkScopes::Ambient,
                opts: crate::ForkOpts::immediate(),
                marker: PhantomData,
            })),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// The shared body of the four `fork*` constructors: only the parent
    /// link, the bound scopes and the start mode differ.
    fn fork_with(
        self,
        parented: bool,
        scopes: ForkScopes,
        opts: crate::ForkOpts,
    ) -> Effect<crate::fiber::FiberHandle<A, E>, E, R> {
        Effect {
            step: Step::Suspend(Box::new(ForkChild {
                inner: self,
                parented,
                scopes,
                opts,
                marker: PhantomData,
            })),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// `Effect.awaitAllChildren` in Effect 4: wait for the children this effect
    /// forked, then hand its value (or its cause) back. A child forked before
    /// this effect ran belongs to an enclosing scope and is not awaited.
    ///
    /// The wait is interruptible: an interrupt ends it at once and the fiber
    /// exits interrupted, except inside an uninterruptible region, which waits
    /// the children out and then exits interrupted.
    pub fn await_all_children(self) -> Self {
        Effect {
            step: Step::Suspend(Box::new(AwaitAllChildren {
                inner: self,
                marker: PhantomData,
            })),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// `Effect.uninterruptible` in Effect 4: run this effect with the fiber's
    /// interruptibility depth raised by one. A single combinator, no region
    /// callback: Effect 4's `uninterruptibleMask(restore => ...)` needs a
    /// `restore` this crate has no `interruptible` counterpart for yet.
    pub fn uninterruptible(self) -> Self {
        Effect {
            step: Step::Suspend(Box::new(Uninterruptible {
                inner: self,
                marker: PhantomData,
            })),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// `Effect.zip(..., { concurrent: true })` in Effect 4: run both legs at
    /// once and pair their values.
    ///
    /// The first failure interrupts the other leg and wins, which is the
    /// difference from the sequential `zip` shape: a leg that never ends
    /// cannot keep a failed sibling from settling the run.
    pub fn zip_concurrent<B, R2>(self, other: Effect<B, E, R2>) -> Effect<(A, B), E, R>
    where
        B: Send + 'static,
        R2: Requirement,
    {
        let env = std::sync::Arc::clone(&self.services);
        Effect::suspend_op(
            ZipConcurrent {
                left: self,
                right: other,
                env: std::sync::Arc::clone(&env),
                marker: PhantomData,
            },
            env,
        )
    }

    /// `Effect.all` in Effect 4: run every effect on a child of the fiber
    /// executing this one and collect the successes in input order.
    ///
    /// The first failure interrupts and releases every live sibling before it
    /// is returned; siblings that never started do not run. The fan-out needs
    /// a fiber to fork from, so it is a defect outside one (use
    /// [`Runtime::run`](crate::Runtime::run) or a managed runtime at the
    /// edge, both of which run the effect on a fiber).
    ///
    /// Concurrency is [`Concurrency`](crate::Concurrency): `Sequential` runs
    /// one child at a time, `Bounded(n)` keeps at most `n` alive, and
    /// `Unbounded` starts every child at once. A sibling that still fails
    /// while it is being stopped (a typed failure from an uninterruptible
    /// region, or a cleanup that dies) joins the first failure's cause, as in
    /// Effect 4; the interrupt it was sent does not, and defects are elected
    /// ([`Cause::absorb_sibling`]). Merging the two is `Cause::combine`, so
    /// `E: PartialEq`, and electing renders the error, so `E: Debug`.
    pub fn all(
        effects: Vec<Effect<A, E, R>>,
        concurrency: crate::concurrency::Concurrency,
    ) -> Effect<Vec<A>, E, R>
    where
        E: std::fmt::Debug + PartialEq,
    {
        let env = crate::service::empty_services();
        Effect::suspend_op(
            FanOut {
                effects,
                concurrency,
                env,
                marker: PhantomData,
            },
            crate::service::empty_services(),
        )
    }

    /// `Effect.all(..., { discard: true })` in Effect 4: the same fan-out with
    /// every result dropped. A failure still fails the run.
    pub fn all_discard(
        effects: Vec<Effect<A, E, R>>,
        concurrency: crate::concurrency::Concurrency,
    ) -> Effect<(), E, R>
    where
        E: std::fmt::Debug + PartialEq,
    {
        Effect::all(effects, concurrency).map(|_| ())
    }

    /// `Effect.race` in Effect 4: run both effects at once and answer with the
    /// first SUCCESS. A failure does not beat a later success; when both fail,
    /// their reasons are concatenated in that order. The loser is interrupted
    /// and released before this returns.
    pub fn race(self, other: Effect<A, E, R>) -> Self {
        let env = std::sync::Arc::clone(&self.services);
        Effect::suspend_op(
            Race {
                left: self,
                right: other,
                first_settles: false,
                env: std::sync::Arc::clone(&env),
                marker: PhantomData,
            },
            env,
        )
    }

    /// `Effect.raceFirst` in Effect 4: the first settlement wins, success or
    /// failure, and the other side is interrupted and released.
    pub fn race_first(self, other: Effect<A, E, R>) -> Self {
        let env = std::sync::Arc::clone(&self.services);
        Effect::suspend_op(
            Race {
                left: self,
                right: other,
                first_settles: true,
                env: std::sync::Arc::clone(&env),
                marker: PhantomData,
            },
            env,
        )
    }

    /// `Effect.timeoutOption` in Effect 4: run the effect against the clock
    /// service's deadline. `Some(value)` when it finishes first, `None` when
    /// the deadline wins (the body is interrupted and released before this
    /// returns).
    pub fn timeout_option(
        self,
        duration: crate::Duration,
    ) -> Effect<Option<A>, E, crate::service::Cons<crate::time::Clock, R>> {
        let env = std::sync::Arc::clone(&self.services);
        Effect::suspend_op(
            TimeoutOption {
                inner: self,
                duration,
                env: std::sync::Arc::clone(&env),
                marker: PhantomData,
            },
            env,
        )
    }

    /// `Effect.timeoutOrElse` in Effect 4: same race as
    /// [`timeout_option`](Self::timeout_option), but the deadline runs the
    /// caller's own effect — which is how a timeout dies or fails on its own
    /// terms instead of being mapped to `None`, and how a pending fallback can
    /// still be interrupted.
    ///
    /// The fallback shares this effect's `R`, so it reads the same services.
    pub fn timeout_or_else(
        self,
        duration: crate::Duration,
        fallback: Effect<A, E, R>,
    ) -> Effect<A, E, crate::service::Cons<crate::time::Clock, R>> {
        let env = std::sync::Arc::clone(&self.services);
        Effect::suspend_op(
            TimeoutOrElse {
                inner: self,
                duration,
                fallback,
                env: std::sync::Arc::clone(&env),
                marker: PhantomData,
            },
            env,
        )
    }

    /// `Effect.forever` in Effect 4: run the effect the factory builds, over
    /// and over, until one run fails.
    ///
    /// A factory rather than a value because this crate's descriptions are
    /// one-shot (a step owns its continuation); Effect 4 can reuse a value.
    ///
    /// The repeat boundary is where an interrupt lands: a body may be
    /// uninterruptible, but it cannot make the next iteration start.
    pub fn forever<F>(build: F) -> Self
    where
        F: FnMut() -> Effect<A, E, R> + Send + 'static,
    {
        let env = crate::service::empty_services();
        Effect::suspend_op(
            Forever {
                build,
                env: std::sync::Arc::clone(&env),
                marker: PhantomData,
            },
            env,
        )
    }

    /// `Effect.uninterruptibleMask` in Effect 4: run `f` masked and hand it a
    /// [`Restore`] that puts one effect back in reach of an interrupt.
    ///
    /// Effect 4's callback shape is kept because it is the only way to express
    /// "masked except here": a plain `uninterruptible` around a plain
    /// `interruptible` cannot name the single region.
    pub fn uninterruptible_mask<F>(f: F) -> Self
    where
        F: FnOnce(Restore) -> Self + Send + 'static,
    {
        Effect::suspend(move || f(Restore)).uninterruptible()
    }

    /// `Effect.interruptible` in Effect 4: the `restore` half of an
    /// uninterruptible region. The depth drops by one for the wrapped effect
    /// and comes back afterwards, so an interrupt requested while masked is
    /// delivered as soon as the region is entered.
    pub fn interruptible(self) -> Self {
        Effect {
            step: Step::Suspend(Box::new(Interruptible {
                inner: self,
                marker: PhantomData,
            })),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// `Effect.acquireUseRelease` in Effect 4: acquire a resource, run `use`
    /// with it, then release it whatever the use did.
    ///
    /// Masking follows Effect 4 phase by phase: the acquire and the release are
    /// uninterruptible, the use is not. So an interrupt that lands during the
    /// acquire still completes it, the use is then skipped, and the release
    /// runs anyway (row 315). A caller that wraps the whole thing in
    /// `uninterruptible` defers that interrupt past the use instead (row 370).
    ///
    /// The release receives the resource and the use's [`Exit`], which is how
    /// Effect 4 lets a cleanup react to how the body ended. A panicking use
    /// becomes a defect in that exit, and the release still runs. When both
    /// the use and the release fail, both are kept (Effect 4's `Cause.combine`).
    ///
    /// `E: PartialEq` because merging two failures is `Cause::combine`, which
    /// dedups equal reasons - Effect 4's own `Equal`/`Hash` rule.
    pub fn acquire_use_release<B, U, Rel>(self, use_fn: U, release_fn: Rel) -> Effect<B, E, R>
    where
        E: std::fmt::Debug,
        A: Clone + Send + 'static,
        B: Send + 'static,
        E: PartialEq,
        U: FnOnce(A) -> Effect<B, E, R> + Send + 'static,
        Rel: FnOnce(A, &Exit<B, E>) -> Effect<(), E> + Send + 'static,
    {
        let env = std::sync::Arc::clone(&self.services);
        Effect::suspend_op(
            AcquireUseRelease {
                acquire: self,
                use_fn,
                release_fn,
                env: std::sync::Arc::clone(&env),
                marker: PhantomData,
            },
            env,
        )
    }

    /// `Effect.onExit` in Effect 4: observe the finished exit, then pass the
    /// original outcome through unchanged. The callback sees exactly the
    /// `Exit` a caller would (success, typed failure, defect, or interrupt),
    /// and the effect's own `A` and `E` are preserved. Exactly one call
    /// happens: the shared slot is taken in whichever arm runs.
    ///
    /// The callback borrows the exit rather than owning it, so no `Clone`
    /// bound on `E` is imposed (Effect 4 hands the exit over by value; a
    /// shared reference carries the same observable claim).
    ///
    /// A panicking callback is a defect, the way a panicking body is: the
    /// panic is caught here and merged into the cause, so `onExit(throwing)`
    /// on a success is `Exit.die` and on an interrupt it is
    /// `[Interrupt, Die]` rather than an unwind past the caller's `exit()`.
    pub fn on_exit<F>(self, f: F) -> Self
    where
        E: std::fmt::Debug,
        F: FnOnce(&Exit<A, E>) + Send + 'static,
    {
        let slot = Arc::new(std::sync::Mutex::new(Some(f)));
        let (success_slot, failure_slot) = (Arc::clone(&slot), Arc::clone(&slot));
        self.fold_e(
            move |value| {
                let exit = Exit::Success(value);
                let defect = run_finalizer(&success_slot, &exit);
                match (exit, defect) {
                    (Exit::Success(a), None) => Effect::succeed(a),
                    (_, Some(defect)) => Effect::fail_with(Cause::die(defect)),
                    (Exit::Failure(_), None) => unreachable!("just built as success"),
                }
            },
            move |cause| {
                let exit = Exit::Failure(cause);
                let defect = run_finalizer(&failure_slot, &exit);
                match exit {
                    Exit::Failure(mut cause) => {
                        // The finalizer's own defect rides beside the body's
                        // reasons, after them, as Effect 4 combines the two.
                        if let Some(defect) = defect {
                            cause.reasons.push(Reason::Die(defect));
                            return Effect::fail_with(cause.elect_defects());
                        }
                        Effect::fail_with(cause)
                    }
                    Exit::Success(_) => unreachable!("just built as failure"),
                }
            },
        )
    }

    /// `Effect.onErrorIf` in Effect 4: run the finalizer only on a failure
    /// whose cause passes `predicate`. Successes, and failures the
    /// predicate declines, skip it; the outcome passes through unchanged.
    pub fn on_error_if<P, F>(self, mut predicate: P, f: F) -> Self
    where
        E: std::fmt::Debug,
        P: FnMut(&Cause<E>) -> bool + Send + 'static,
        F: FnOnce(&Cause<E>) + Send + 'static,
    {
        self.on_exit(move |exit| {
            if let Exit::Failure(cause) = exit
                && predicate(cause)
            {
                f(cause);
            }
        })
    }

    /// `Effect.onErrorFilter` in Effect 4: the `Filter` shape over the
    /// failure cause. `Ok(pass)` hands the pass value and the cause to the
    /// finalizer; `Err` and success exits skip it.
    pub fn on_error_filter<B, X, S, F>(self, selector: S, f: F) -> Self
    where
        E: std::fmt::Debug,
        B: Send + 'static,
        S: FnOnce(&Cause<E>) -> std::result::Result<B, X> + Send + 'static,
        F: FnOnce(B, &Cause<E>) + Send + 'static,
    {
        self.on_exit(move |exit| {
            if let Exit::Failure(cause) = exit
                && let Ok(pass) = selector(cause)
            {
                f(pass, cause);
            }
        })
    }

    /// `Effect.onExitIf` in Effect 4: run the finalizer only when the exit
    /// passes `predicate`. The exit itself decides, so a success exit can
    /// carry its own finalizer.
    pub fn on_exit_if<P, F>(self, mut predicate: P, f: F) -> Self
    where
        E: std::fmt::Debug,
        P: FnMut(&Exit<A, E>) -> bool + Send + 'static,
        F: FnOnce(&Exit<A, E>) + Send + 'static,
    {
        self.on_exit(move |exit| {
            if predicate(exit) {
                f(exit);
            }
        })
    }

    /// `Effect.onExitFilter` in Effect 4: the `Filter` shape over the exit.
    /// `Ok(pass)` hands the pass value and the original exit to the
    /// finalizer; `Err` skips it.
    pub fn on_exit_filter<B, X, S, F>(self, selector: S, f: F) -> Self
    where
        E: std::fmt::Debug,
        B: Send + 'static,
        S: FnOnce(&Exit<A, E>) -> std::result::Result<B, X> + Send + 'static,
        F: FnOnce(B, &Exit<A, E>) + Send + 'static,
    {
        self.on_exit(move |exit| {
            if let Ok(pass) = selector(exit) {
                f(pass, exit);
            }
        })
    }

    /// Handle the typed error channel, as Effect 4's `catch`
    /// (`findRecoverableError`): the handler gets the cause's first `Fail`,
    /// even beside other failures or an interrupt. A cause with a `Die` is
    /// not recoverable and passes through; so does a cause with no `Fail`.
    ///
    /// A cause that has a `Die` re-raises with every `Fail` turned into a
    /// `Die` ([`Cause::elect_defects`]), as Effect 4 does; that is why `E`
    /// must be `Debug`: the error becomes the defect's message.
    pub fn catch<F>(self, on_fail: F) -> Self
    where
        E: std::fmt::Debug,
        F: FnOnce(E) -> Self + Send + 'static,
    {
        self.fold_e(Effect::succeed, move |mut cause| {
            if cause.has_dies() {
                return Effect::fail_with(cause.elect_defects());
            }
            match cause
                .reasons
                .iter()
                .position(|r| matches!(r, Reason::Fail(_)))
            {
                Some(i) => match cause.reasons.swap_remove(i) {
                    Reason::Fail(e) => on_fail(e),
                    _ => unreachable!("position found a Fail"),
                },
                None => Effect::fail_with(cause),
            }
        })
    }

    /// `Effect.catchIf` in Effect 4: recover a clean typed failure only when
    /// `predicate` accepts the error. A rejected error is re-raised, so the
    /// combinator never recovers an error it did not name.
    pub fn catch_if<P, F>(self, mut predicate: P, handler: F) -> Self
    where
        E: std::fmt::Debug,
        P: FnMut(&E) -> bool + Send + 'static,
        F: FnOnce(E) -> Self + Send + 'static,
    {
        self.catch(move |e| {
            if predicate(&e) {
                handler(e)
            } else {
                Effect::fail(e)
            }
        })
    }

    /// `Effect.catchIf` with Effect 4's third argument: a refinement that
    /// declines the error hands it to `or_else` instead of re-raising it.
    /// The declared error type already covers both branches, so `or_else`
    /// receives `E` and nothing is widened.
    pub fn catch_if_else<P, F, G>(self, mut predicate: P, handler: F, or_else: G) -> Self
    where
        E: std::fmt::Debug,
        P: FnMut(&E) -> bool + Send + 'static,
        F: FnOnce(E) -> Self + Send + 'static,
        G: FnOnce(E) -> Self + Send + 'static,
    {
        self.catch(move |e| {
            if predicate(&e) {
                handler(e)
            } else {
                or_else(e)
            }
        })
    }

    /// `Effect.catchTag`: recover a clean typed failure whose tag is `tag`.
    ///
    /// The tag is read from the value, not the type: one enum may carry several
    /// tags. A failure with another tag, a defect, or an interruption passes
    /// through untouched, because this is [`catch_if`](Effect::catch_if) with
    /// the predicate spelled as a tag.
    pub fn catch_tag<F>(self, tag: &'static str, handler: F) -> Self
    where
        E: std::fmt::Debug,
        E: crate::tagged::TaggedError,
        F: FnOnce(E) -> Self + Send + 'static,
    {
        self.catch_if(
            move |error| crate::tagged::TaggedError::tag(error) == tag,
            handler,
        )
    }

    /// `Effect.orElseSucceed`: recover any clean typed failure with a value
    /// built when the handler runs. A defect or an interruption still passes
    /// through, because this is [`catch`](Effect::catch) with a success
    /// handler.
    pub fn or_else_succeed<F>(self, value: F) -> Self
    where
        E: std::fmt::Debug,
        F: FnOnce() -> A + Send + 'static,
    {
        self.catch(move |_| Effect::succeed(value()))
    }

    /// `Effect.catchTags`: one handler per tag, and `or_else` for the rest.
    ///
    /// The handler for the failure's tag runs; a tag with no handler hands the
    /// failure to `or_else`, so the combinator never swallows a failure it did
    /// not name. Effect 4's two forms are this one call: one handler listed
    /// under several tags is its array form, distinct handlers its record form.
    pub fn catch_tags<G>(
        self,
        handlers: Vec<(&'static str, Box<dyn FnOnce(E) -> Self + Send>)>,
        or_else: G,
    ) -> Self
    where
        E: std::fmt::Debug,
        E: crate::tagged::TaggedError,
        G: FnOnce(E) -> Self + Send + 'static,
    {
        self.catch(move |error| {
            let mut handlers = handlers;
            let tag = crate::tagged::TaggedError::tag(&error);
            match handlers.iter().position(|(name, _)| *name == tag) {
                Some(index) => (handlers.swap_remove(index).1)(error),
                None => or_else(error),
            }
        })
    }

    /// `Effect.tapErrorTag`: run `tap` on a failure whose tag is `tag`, then
    /// re-raise that same failure.
    ///
    /// The failure is not recovered: the exit is the one the original effect
    /// produced, which is what makes this a tap and not a handler.
    pub fn tap_error_tag<F, B>(self, tag: &'static str, tap: F) -> Self
    where
        E: std::fmt::Debug,
        E: crate::tagged::TaggedError + Clone,
        F: FnOnce(&E) -> Effect<B, E, R> + Send + 'static,
        B: Send + 'static,
    {
        self.catch_tag(tag, move |error: E| {
            let again = error.clone();
            tap(&error).flat_map(move |_| Effect::fail(again))
        })
    }

    /// Handle defects, as Effect 4's `catchDefect` (`findDefect`): fires
    /// whenever the cause has a `Die`, beside failures or interrupts or not,
    /// and hands over every defect in order (Effect 4 hands over the first).
    pub fn catch_defect<F>(self, on_defects: F) -> Self
    where
        F: FnOnce(Vec<Defect>) -> Self + Send + 'static,
    {
        self.fold_e(Effect::succeed, move |cause| {
            if cause.has_dies() {
                let defects = cause.reasons.into_iter().filter_map(|r| match r {
                    Reason::Die(d) => Some(d),
                    _ => None,
                });
                on_defects(defects.collect())
            } else {
                Effect::fail_with(cause)
            }
        })
    }

    /// Handle the whole cause: the only combinator that sees `Fail`, `Die`,
    /// and `Interrupt` together. Library code does not call this.
    ///
    /// An interrupt requested from outside the effect ends it without being
    /// offered here; [`CatchCause`] carries the rule and the why.
    pub fn catch_cause<F>(self, on_cause: F) -> Self
    where
        F: FnOnce(Cause<E>) -> Self + Send + 'static,
    {
        let env = std::sync::Arc::clone(&self.services);
        Effect::suspend_op(
            CatchCause {
                inner: self,
                on_cause,
                env: std::sync::Arc::clone(&env),
            },
            env,
        )
    }

    /// `Effect.onInterrupt` in Effect 4: run `f` when the effect ends
    /// interrupted, then pass the exit through unchanged.
    ///
    /// Built on `on_exit` on purpose: an interrupt requested from outside ends
    /// the run without offering it to `catchCause`, but the exit still says
    /// it was interrupted, which is all this combinator needs.
    pub fn on_interrupt<F>(self, f: F) -> Self
    where
        E: std::fmt::Debug,
        F: FnOnce() + Send + 'static,
    {
        let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(f)));
        self.on_exit(move |exit| {
            if let Exit::Failure(cause) = exit
                && cause.is_interrupted()
                && let Some(callback) = slot.lock().unwrap().take()
            {
                callback();
            }
        })
    }

    /// `Effect.sandbox` in Effect 4: reify the whole cause as a typed failure,
    /// so a caller can inspect a defect or an interrupt through the error
    /// channel.
    ///
    /// Deliberately on `fold_e`, not `catch_cause`: sandbox is the spelling
    /// that *must* see an interrupt, which is the opposite of the rule
    /// [`CatchCause`] enforces.
    pub fn sandbox(self) -> Effect<A, Cause<E>, R>
    where
        E: Send + 'static,
    {
        self.fold_e(Effect::succeed, Effect::fail)
    }

    /// `Effect.flip` in Effect 4: swap the success and the typed failure.
    ///
    /// Only a clean single typed failure becomes a value; a cause that also
    /// carries a defect or an interrupt has no `E` to hand back, so it stays
    /// a failure and names the reason it could not be flipped.
    pub fn flip(self) -> Effect<E, A, R>
    where
        A: Send + Clone + 'static,
        E: Send + Clone + 'static,
    {
        self.fold_e(
            |value: A| Effect::<E, A, R>::fail(value),
            |cause: Cause<E>| match cause.failure().cloned() {
                Some(error) => Effect::<E, A, R>::succeed(error),
                // Defects and interrupts have no `E` to hand back, so the flip
                // cannot be made: say so instead of inventing a value.
                None => Effect::<E, A, R>::die(Defect::new(
                    "flip applied to a cause with no single typed failure",
                )),
            },
        )
    }

    /// `Effect.catchCauseIf` in Effect 4: recover from any failure whose
    /// whole cause passes `predicate`. A declined cause is re-raised
    /// unchanged, every reason preserved.
    pub fn catch_cause_if<P, F>(self, mut predicate: P, handler: F) -> Self
    where
        P: FnMut(&Cause<E>) -> bool + Send + 'static,
        F: FnOnce(Cause<E>) -> Self + Send + 'static,
    {
        self.catch_cause(move |cause| {
            if predicate(&cause) {
                handler(cause)
            } else {
                Effect::fail_cause(cause)
            }
        })
    }

    /// `Effect.catchCauseFilter` in Effect 4: Effect 4's `Filter` shape, a
    /// `Result` selector over the cause. `Ok(pass)` routes the cause to the
    /// handler; `Err` declines and re-raises the cause unchanged.
    pub fn catch_cause_filter<B, X, S, H>(self, selector: S, handler: H) -> Self
    where
        B: Send + 'static,
        S: FnOnce(&Cause<E>) -> std::result::Result<B, X> + Send + 'static,
        H: FnOnce(B, Cause<E>) -> Self + Send + 'static,
    {
        self.catch_cause(move |cause| match selector(&cause) {
            Ok(pass) => handler(pass, cause),
            Err(_) => Effect::fail_cause(cause),
        })
    }

    /// `Effect.tapCauseIf` in Effect 4: observe the cause of any failure the
    /// predicate accepts, then re-raise it unchanged. A success never
    /// presents a cause, so the observer stays out of the way.
    pub fn tap_cause_if<P, F>(self, predicate: P, f: F) -> Self
    where
        P: FnMut(&Cause<E>) -> bool + Send + 'static,
        F: FnOnce(&Cause<E>) + Send + 'static,
    {
        self.catch_cause_if(predicate, move |cause| {
            f(&cause);
            Effect::fail_cause(cause)
        })
    }

    /// `Effect.tapCauseFilter` in Effect 4: the `Filter` shape over the
    /// cause. The observer receives the selector's pass value and the
    /// cause; a declined cause is re-raised without observation.
    pub fn tap_cause_filter<B, X, S, F>(self, selector: S, f: F) -> Self
    where
        B: Send + 'static,
        S: FnOnce(&Cause<E>) -> std::result::Result<B, X> + Send + 'static,
        F: FnOnce(B, &Cause<E>) + Send + 'static,
    {
        self.catch_cause(move |cause| match selector(&cause) {
            Ok(pass) => {
                f(pass, &cause);
                Effect::fail_cause(cause)
            }
            Err(_) => Effect::fail_cause(cause),
        })
    }

    /// An effect that runs `thunk` when interpreted, not when built. The thunk
    /// must be pure work: panics escape to the fiber supervisor, which turns
    /// them into [`Reason::Die`] at the boundary.
    pub fn sync<F>(thunk: F) -> Self
    where
        F: FnOnce() -> A + Send + 'static,
    {
        Self {
            step: Step::Sync(Box::new(thunk)),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    pub(crate) fn suspend_op(
        op: impl ErasedStep<A, E> + 'static,
        env: crate::service::Services,
    ) -> Self {
        Self {
            step: Step::Suspend(Box::new(op)),
            services: env,
            marker: PhantomData,
        }
    }

    /// `Effect.suspend` in Effect 4: build the description only when it is
    /// interpreted. That is what makes a recursive description finite to
    /// build, and what lets the interpreter run its chain without growing the
    /// call stack (row 2713).
    pub fn suspend<F>(build: F) -> Self
    where
        F: FnOnce() -> Effect<A, E, R> + Send + 'static,
    {
        Self::suspend_op(
            Defer {
                build,
                marker: PhantomData,
            },
            crate::service::empty_services(),
        )
    }

    /// Lazily apply `cont` to the success value. `cont` never runs on failure.
    pub fn flat_map<B, F>(self, cont: F) -> Effect<B, E, R>
    where
        B: Send + 'static,
        F: FnOnce(A) -> Effect<B, E, R> + Send + 'static,
    {
        let env = std::sync::Arc::clone(&self.services);
        Effect::suspend_op(
            FlatMap {
                first: self,
                cont,
                env: std::sync::Arc::clone(&env),
                marker: PhantomData,
            },
            env,
        )
    }

    /// Lazily apply `f` to the success value.
    pub fn map<B, F>(self, f: F) -> Effect<B, E, R>
    where
        B: Send + 'static,
        F: FnOnce(A) -> B + Send + 'static,
    {
        self.flat_map(move |a| Effect::succeed(f(a)))
    }

    /// Fold success and failure into a new effect, possibly with a different
    /// error channel. Private: only `result`, `exit`, and `or_die` narrow it.
    fn fold_e<B, E2, FS, FF>(self, on_success: FS, on_failure: FF) -> Effect<B, E2, R>
    where
        B: Send + 'static,
        E2: Send + 'static,
        FS: FnOnce(A) -> Effect<B, E2, R> + Send + 'static,
        FF: FnOnce(Cause<E>) -> Effect<B, E2, R> + Send + 'static,
    {
        let env = std::sync::Arc::clone(&self.services);
        Effect::suspend_op(
            FoldE {
                first: self,
                on_success,
                on_failure,
                env: std::sync::Arc::clone(&env),
                marker: PhantomData,
            },
            env,
        )
    }

    /// Fold the typed failure into the success channel as [`Err`]. Only a
    /// clean single `Fail` converts: defects and interrupts are preserved as
    /// failures, never smuggled into `Ok`. Needs [`std::fmt::Debug`] on `E`
    /// to render a failure that shares its cause with other reasons.
    pub fn result(self) -> Effect<Result<A, E>, std::convert::Infallible, R>
    where
        E: std::fmt::Debug,
    {
        self.fold_e(
            move |a| Effect::succeed(Ok(a)),
            move |mut cause| {
                // Effect 4's `findRecoverableError`: a cause with a `Die`
                // re-raises with every `Fail` elected to a `Die`; otherwise
                // the first `Fail` is the error, and a cause without one
                // (interrupts only) re-raises unchanged.
                if cause.has_dies() {
                    return Effect::die_like(cause.elect_defects(), "result");
                }
                match cause
                    .reasons
                    .iter()
                    .position(|r| matches!(r, Reason::Fail(_)))
                {
                    Some(i) => match cause.reasons.swap_remove(i) {
                        Reason::Fail(e) => Effect::succeed(Err(e)),
                        _ => unreachable!("position found a Fail"),
                    },
                    None => Effect::die_like(cause, "result"),
                }
            },
        )
    }

    /// Reify the outcome as [`Exit`] data. Lossless: the cause keeps its `E`.
    pub fn exit(self) -> Effect<Exit<A, E>, std::convert::Infallible, R> {
        self.fold_e(
            move |a| Effect::succeed(Exit::Success(a)),
            move |cause| Effect::succeed(Exit::Failure(cause)),
        )
    }

    /// Erase the typed channel: failures become defects. `Die` and
    /// `Interrupt` pass through untouched; an interrupt is still not a
    /// failure after `or_die`.
    pub fn or_die(self) -> Effect<A, std::convert::Infallible, R>
    where
        E: std::fmt::Debug,
    {
        self.fold_e(
            move |a| Effect::succeed(a),
            move |cause| Effect::die_like(cause, "or_die"),
        )
    }

    /// `Effect.mapError` in Effect 4: translate the typed failure channel.
    ///
    /// The direction a service read needs. `use_service::<T>()` is
    /// `Infallible`, because resolving a tag either succeeds or is a defect;
    /// but the `Err` a `Program` declares is a real typed channel, and the
    /// two do not unify. Without this, `use_service` could not be composed
    /// into an [`Interpret`] at all, which is why
    /// [`Effect::provide_from`] needs it rather than standing alone.
    ///
    /// A defect or an interrupt is not a typed failure, so it passes through
    /// untouched: [`Cause::map`] keeps every non-`Fail` reason and every
    /// annotation verbatim, so the four outcomes stay apart.
    pub fn map_err<F, E2>(self, on_error: F) -> Effect<A, E2, R>
    where
        F: Fn(E) -> E2 + Send + 'static,
        E2: Send + 'static,
    {
        self.fold_e(
            move |a| Effect::succeed(a),
            move |cause| Effect::fail_cause(cause.map(on_error)),
        )
    }

    /// Re-raise a cause verbatim (`Effect.failCause` in Effect 4): every
    /// reason survives unchanged, so a `Fail` stays a typed failure and a
    /// `Die` stays a defect.
    ///
    /// Public because cause-observing combinators outside this crate (the
    /// stream `tapCause`/`catchDefect` family) must re-raise what they saw
    /// without collapsing the typed/defect distinction, which `die_like`
    /// deliberately does.
    pub fn fail_cause(cause: Cause<E>) -> Self {
        Self {
            step: Step::Fail(cause),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// Build a defect-channel effect from any cause: `Die`/`Interrupt`
    /// reasons survive as-is, `Fail` renders to a defect. Private: only
    /// `result` and `or_die` narrow the error channel.
    fn die_like(cause: Cause<E>, context: &'static str) -> Effect<A, std::convert::Infallible, R>
    where
        E: std::fmt::Debug,
    {
        let mut out = Cause::empty();
        for reason in cause.reasons {
            out.reasons.push(match reason {
                Reason::Fail(e) => Reason::Die(Defect::new(format!("{context}: {e:?}"))),
                Reason::Die(d) => Reason::Die(d),
                Reason::Interrupt { fiber_id } => Reason::Interrupt { fiber_id },
            });
        }
        Effect {
            step: Step::Fail(out),
            services: crate::service::empty_services(),
            marker: PhantomData,
        }
    }

    /// Interpret a description with no async operations to completion. The
    /// one place interpretation happens; `pub(crate)` so only this crate's
    /// executor (and its unit tests) can run descriptions.
    pub(crate) fn run_sync(self) -> Result<A, Cause<E>> {
        self.run_sync_with(&crate::service::empty_services())
    }

    pub(crate) fn run_sync_with(self, outer: &crate::service::Services) -> Result<A, Cause<E>> {
        let Effect { step, services, .. } = self;
        // The fiber whose interrupt flag this run observes. Read once: a tag
        // cannot change under a running effect, and a run outside a fiber has
        // none, so `Runtime::run` on the current thread is never interrupted.
        let fiber = ambient_fiber(outer);
        // Frames live here, not on the call stack: a description nested ten
        // thousand `flat_map`s deep runs in one loop.
        let mut frames: Vec<Box<dyn Frame<E>>> = Vec::new();
        // Poll before the first step, not only between steps. `enter_step` runs
        // a `Suspend` op (and its own nested run) on the spot, so without this
        // a pending interrupt would let one more effect start, which is the
        // "restore delivers the pending interrupt, the restored effect never
        // runs" row (Effect.test.ts:2337).
        if let Some(fiber) = &fiber
            && fiber.is_interrupted()
            && !fiber.is_masked()
        {
            return Err(Cause::interrupt(Some(fiber.id())));
        }
        let mut drive = enter_step(step, &services, outer);
        loop {
            // Poll between steps, never inside one: an atomic effect runs to
            // its own end, and an endless chain of `flat_map`s stops here. A
            // masked run (a release) finishes first (L7).
            //
            // A failure that is already in hand keeps its own reasons and
            // gains the interrupt; only a value is discarded. Replacing the
            // cause would lose the body's failure at exactly the boundary the
            // Effect 4 keeps both (a failure held while awaiting children).
            if let Some(fiber) = &fiber
                && fiber.is_interrupted()
                && !fiber.is_masked()
            {
                return match drive {
                    Drive::Fail(mut cause) => {
                        if !cause.is_interrupted() {
                            cause.reasons.push(Reason::Interrupt {
                                fiber_id: Some(fiber.id()),
                            });
                        }
                        Err(cause)
                    }
                    _ => Err(Cause::interrupt(Some(fiber.id()))),
                };
            }
            match drive {
                Drive::Fail(cause) => return Err(cause),
                Drive::Done(value) => match frames.pop() {
                    None => {
                        return match value.0.downcast::<A>() {
                            Ok(value) => Ok(*value),
                            // Unreachable when the types line up; a defect beats
                            // a panic a caller could not act on.
                            Err(_) => Err(Cause::die(Defect::new(
                                "interpreter finished with the wrong value type",
                            ))),
                        };
                    }
                    Some(frame) => drive = frame.resume(value),
                },
                Drive::Pending { advance, frame } => {
                    frames.push(frame);
                    drive = advance();
                }
            }
        }
    }
}

/// The fiber this run belongs to, when its ambient services carry one.
///
/// Only the spawn seams inject [`FiberTag`](crate::fiber::FiberTag), and
/// `provide` cannot forge it, so a tag found here is the fiber actually
/// executing the effect.
fn ambient_fiber(scope: &crate::service::Services) -> Option<crate::fiber::Fiber> {
    let any = scope.get_tag(<crate::fiber::FiberTag as crate::ServiceTag>::ID)?;
    any.downcast_ref::<crate::fiber::Fiber>().cloned()
}

/// The scope `Effect::scoped` installed for this run, if any.
fn ambient_scope(scope: &crate::service::Services) -> Option<std::sync::Arc<crate::Scope>> {
    let any = scope.get_tag(<crate::scope::ScopeTag as crate::ServiceTag>::ID)?;
    any.downcast_ref::<std::sync::Arc<crate::Scope>>().cloned()
}

/// One step of the interpreter: resolve the step's own services, then hand it
/// either a finished value or a continuation to run later.
fn enter_effect<A, E, R>(effect: Effect<A, E, R>, outer: &crate::service::Services) -> Drive<E>
where
    A: Send + 'static,
    E: Send + 'static,
    R: Requirement,
{
    let Effect { step, services, .. } = effect;
    enter_step(step, &services, outer)
}

fn enter_step<A, E>(
    step: Step<A, E>,
    services: &crate::service::Services,
    outer: &crate::service::Services,
) -> Drive<E>
where
    A: Send + 'static,
    E: Send + 'static,
{
    let scope = crate::service::merged_services(outer, services);
    // A tag provided twice with distinct values poisons the whole build:
    // any run Dies, even with no `Use` node left to observe it.
    if let Some(id) = scope.conflict() {
        return Drive::Fail(Cause::die(Defect::new(format!(
            "ambiguous tag: {id} (provided twice with distinct values)"
        ))));
    }
    match step {
        Step::Succeed(a) => Drive::Done(Erased(Box::new(a))),
        Step::Fail(cause) => Drive::Fail(cause),
        Step::Sync(thunk) => Drive::Done(Erased(Box::new(thunk()))),
        Step::Suspend(op) => op.drive(&scope),
        Step::Use { id, read } => match scope.get_tag(id) {
            Some(any) => match read(any) {
                Some(a) => Drive::Done(Erased(Box::new(a))),
                None => Drive::Fail(Cause::die(Defect::new(format!(
                    "service type mismatch for tag: {id}"
                )))),
            },
            None => Drive::Fail(Cause::die(Defect::new(format!("missing service: {id}")))),
        },
        Step::ReadRef { id, apply } => Drive::Done(Erased(Box::new(apply(scope.get_ref(id))))),
    }
}

/// An infallible description satisfies any error channel vacuously: the
/// step cannot fail, so the target `E` is a widening, not a claim. The
/// Effect 4 gets this from variance over `never`; Rust states it.
pub fn widen_infallible<E, A>(effect: Effect<A, std::convert::Infallible, ()>) -> Effect<A, E, ()>
where
    A: Send + 'static,
    E: Send + 'static,
{
    effect.map_err(|never| match never {})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn calls() -> (Arc<AtomicUsize>, impl Fn() + Send + 'static) {
        let n = Arc::new(AtomicUsize::new(0));
        let bump = {
            let n = n.clone();
            move || {
                n.fetch_add(1, Ordering::SeqCst);
            }
        };
        (n, bump)
    }

    #[test]
    fn sync_runs_thunk_to_value() {
        let e: Effect<i32, String> = Effect::sync(|| 6 * 7);
        assert_eq!(e.run_sync(), Ok(42));
    }

    #[test]
    fn descriptions_rerun_each_interpretation() {
        let (n, bump) = calls();
        let e: Effect<(), String> = Effect::sync(bump);
        assert_eq!(n.load(Ordering::SeqCst), 0);
        assert!(e.run_sync().is_ok());
        // Rebuild: effects are values, running consumes; a fresh build runs again.
        let (n2, bump2) = calls();
        let _ = n2;
        let e2: Effect<(), String> = Effect::sync(bump2);
        assert!(e2.run_sync().is_ok());
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn flat_map_composes_and_short_circuits() {
        let (n, bump) = calls();
        let e: Effect<i32, String> = Effect::succeed(21).flat_map(move |a| {
            bump();
            Effect::succeed(a * 2)
        });
        assert_eq!(e.run_sync(), Ok(42));
        assert_eq!(n.load(Ordering::SeqCst), 1);

        // Continuation never runs on failure; the cause survives.
        let (m, bump2) = calls();
        let f: Effect<i32, String> = Effect::fail("no".to_string()).flat_map(move |a: i32| {
            bump2();
            Effect::succeed(a)
        });
        assert_eq!(f.run_sync(), Err(Cause::fail("no".to_string())));
        assert_eq!(m.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn with_fiber_outside_a_fiber_is_a_defect() {
        // The public edge now always runs on a fiber, but the interpreter can
        // still be driven directly (`run_sync`); the fault path stays
        // fail-closed rather than inventing a stand-in fiber.
        let (n, bump) = calls();
        let e: Effect<u64, String> = Effect::with_fiber(move |_| {
            bump();
            Effect::<u64, String>::succeed(1)
        });
        match e.run_sync() {
            Err(cause) => {
                assert!(cause.failure().is_none());
                assert_eq!(cause.defects().len(), 1);
                assert!(cause.defects()[0].message.contains("outside a fiber"));
            }
            Ok(_) => panic!("a fiberless run must refuse before calling the body"),
        }
        assert_eq!(n.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn map_skips_defects() {
        let (n, bump) = calls();
        let e: Effect<i32, String> =
            Effect::<i32, String>::die(Defect::new("boom")).map(move |a| {
                bump();
                a + 1
            });
        let cause = e.run_sync().expect_err("die must stay failure");
        assert_eq!(cause.defects().len(), 1);
        assert_eq!(n.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn result_converts_only_clean_failures() {
        let ok: Effect<Result<i32, String>, Infallible> = Effect::succeed(1_i32).result();
        assert_eq!(ok.run_sync(), Ok(Ok(1)));

        let err: Effect<Result<i32, String>, Infallible> = Effect::fail("bad".to_string()).result();
        assert_eq!(err.run_sync(), Ok(Err("bad".to_string())));

        // A defect is never smuggled into Ok(Err(..)).
        let die: Effect<i32, String> = Effect::die(Defect::new("boom"));
        let r = die.result().run_sync().expect_err("die stays failure");
        assert_eq!(r.defects().len(), 1);
        assert!(r.failure().is_none());

        // Interrupts stay interrupts.
        let intr: Effect<i32, String> = Effect {
            step: Step::Fail(Cause::interrupt(None)),
            services: crate::service::empty_services(),
            marker: PhantomData,
        };
        let r = intr
            .result()
            .run_sync()
            .expect_err("interrupt stays failure");
        assert!(matches!(r.reasons.as_slice(), [Reason::Interrupt { .. }]));
    }

    #[test]
    fn exit_reifies_losslessly() {
        let s: Effect<Exit<i32, String>, Infallible> = Effect::succeed(7).exit();
        assert_eq!(s.run_sync(), Ok(Exit::Success(7)));

        let f: Effect<Exit<i32, String>, Infallible> = Effect::fail("x".to_string()).exit();
        assert_eq!(
            f.run_sync(),
            Ok(Exit::Failure(Cause::fail("x".to_string())))
        );
    }

    #[test]
    fn or_die_kills_types_not_signals() {
        let f: Effect<i32, String> = Effect::fail("bad".to_string());
        let r = f.or_die().run_sync().expect_err("fail becomes die");
        assert_eq!(r.defects().len(), 1);
        assert!(r.defects()[0].message.contains("bad"));

        let d: Effect<i32, String> = Effect::die(Defect::new("orig"));
        let r = d.or_die().run_sync().expect_err("die stays die");
        assert_eq!(r.defects()[0].message, "orig");

        let i: Effect<i32, String> = Effect {
            step: Step::Fail(Cause::interrupt(None)),
            services: crate::service::empty_services(),
            marker: PhantomData,
        };
        let r = i
            .or_die()
            .run_sync()
            .expect_err("interrupt stays interrupt");
        assert!(matches!(r.reasons.as_slice(), [Reason::Interrupt { .. }]));
    }
}
