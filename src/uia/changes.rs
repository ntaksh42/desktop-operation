//! UI Automation notification subscriptions for element waits.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::SAFEARRAY;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;
use windows::core::{Ref, Result, implement};

use super::{ComApartment, create_automation, set_transaction_timeout};

pub(crate) struct Watch {
    id: u64,
    roots: Vec<isize>,
    state: Arc<WatchState>,
    changes: Receiver<()>,
    worker: &'static Sender<Request>,
}

struct WatchState {
    ready: AtomicBool,
    changes: SyncSender<()>,
}

impl Watch {
    pub(crate) fn start(roots: Vec<isize>, deadline: Instant) -> Option<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        static WORKER: OnceLock<Option<Sender<Request>>> = OnceLock::new();

        let worker = WORKER
            .get_or_init(|| {
                let (send, receive) = mpsc::channel();
                std::thread::Builder::new()
                    .name("uia-change-subscriptions".into())
                    .spawn(move || run_worker(receive))
                    .ok()?;
                Some(send)
            })
            .as_ref()?;

        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (send, changes) = mpsc::sync_channel(1);
        let state = Arc::new(WatchState {
            ready: AtomicBool::new(false),
            changes: send,
        });
        worker
            .send(Request::Subscribe {
                id,
                roots: roots.clone(),
                deadline,
                state: Arc::downgrade(&state),
            })
            .ok()?;
        Some(Self {
            id,
            roots,
            state,
            changes,
            worker,
        })
    }

    pub(crate) fn covers(&self, roots: &[isize]) -> bool {
        self.roots == roots
    }

    pub(crate) fn ready(&self) -> bool {
        self.state.ready.load(Ordering::Acquire)
    }

    pub(crate) fn wait(&self, delay: Duration) -> bool {
        self.changes.recv_timeout(delay).is_ok()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.worker.send(Request::Unsubscribe(self.id));
    }
}

enum Request {
    Subscribe {
        id: u64,
        roots: Vec<isize>,
        deadline: Instant,
        state: Weak<WatchState>,
    },
    Unsubscribe(u64),
}

// Keep registration, removal and the UIA objects on the same MTA thread.
// A slow provider must not hold up a WaitFor call's ordinary polling.
fn run_worker(receive: Receiver<Request>) {
    let Ok(_apartment) = ComApartment::enter() else {
        return;
    };
    let mut subscriptions = HashMap::new();
    for request in receive {
        match request {
            Request::Subscribe {
                id,
                roots,
                deadline,
                state,
            } => {
                if let Some(subscription) = Subscription::new(&roots, deadline, state) {
                    subscriptions.insert(id, subscription);
                }
            }
            Request::Unsubscribe(id) => {
                subscriptions.remove(&id);
            }
        }
    }
}

struct Subscription {
    automation: IUIAutomation,
    property: IUIAutomationPropertyChangedEventHandler,
    structure: IUIAutomationStructureChangedEventHandler,
    elements: Vec<IUIAutomationElement>,
}

impl Subscription {
    fn new(roots: &[isize], deadline: Instant, state: Weak<WatchState>) -> Option<Self> {
        if state.strong_count() == 0 || Instant::now() >= deadline {
            return None;
        }
        let automation = create_automation().ok()?;
        let property = ChangeHandler(state.clone()).into();
        let structure = ChangeHandler(state.clone()).into();
        let mut subscription = Self {
            automation,
            property,
            structure,
            elements: Vec::new(),
        };
        for &root in roots {
            let remaining = deadline.checked_duration_since(Instant::now())?;
            if state.strong_count() == 0 {
                return None;
            }
            set_transaction_timeout(
                &subscription.automation,
                remaining.min(Duration::from_millis(500)),
            )
            .ok()?;
            subscription.add_root(root).ok()?;
        }
        state.upgrade()?.ready.store(true, Ordering::Release);
        Some(subscription)
    }

    fn add_root(&mut self, root: isize) -> Result<()> {
        unsafe {
            let element = self.automation.ElementFromHandle(HWND(root as *mut _))?;
            self.automation.AddStructureChangedEventHandler(
                &element,
                TreeScope_Subtree,
                None,
                &self.structure,
            )?;
            if let Err(error) = self.automation.AddPropertyChangedEventHandlerNativeArray(
                &element,
                TreeScope_Subtree,
                None,
                &self.property,
                &[
                    UIA_IsEnabledPropertyId,
                    UIA_NamePropertyId,
                    UIA_IsOffscreenPropertyId,
                ],
            ) {
                let _ = self
                    .automation
                    .RemoveStructureChangedEventHandler(&element, &self.structure);
                return Err(error);
            }
            self.elements.push(element);
            Ok(())
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        for element in &self.elements {
            unsafe {
                let _ = self
                    .automation
                    .RemovePropertyChangedEventHandler(element, &self.property);
                let _ = self
                    .automation
                    .RemoveStructureChangedEventHandler(element, &self.structure);
            }
        }
    }
}

#[implement(
    IUIAutomationPropertyChangedEventHandler,
    IUIAutomationStructureChangedEventHandler
)]
struct ChangeHandler(Weak<WatchState>);

impl ChangeHandler {
    fn signal(&self) {
        if let Some(state) = self.0.upgrade() {
            // One pending wake is enough. Never block or read UIA in the callback.
            let _ = state.changes.try_send(());
        }
    }
}

impl IUIAutomationPropertyChangedEventHandler_Impl for ChangeHandler_Impl {
    fn HandlePropertyChangedEvent(
        &self,
        _: Ref<IUIAutomationElement>,
        _: UIA_PROPERTY_ID,
        _: &VARIANT,
    ) -> Result<()> {
        self.signal();
        Ok(())
    }
}

impl IUIAutomationStructureChangedEventHandler_Impl for ChangeHandler_Impl {
    fn HandleStructureChangedEvent(
        &self,
        _: Ref<IUIAutomationElement>,
        _: StructureChangeType,
        _: *const SAFEARRAY,
    ) -> Result<()> {
        self.signal();
        Ok(())
    }
}
