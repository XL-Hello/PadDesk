use std::{future::Future, sync::Mutex};

use tokio::sync::watch;

use crate::FfiError;

#[derive(Default)]
pub(crate) struct CancellableOperation {
    active: Mutex<Option<watch::Sender<bool>>>,
}

impl CancellableOperation {
    pub(crate) async fn wait<T>(
        &self,
        in_progress: FfiError,
        cancelled: FfiError,
        operation: impl Future<Output = Result<T, FfiError>>,
    ) -> Result<T, FfiError> {
        let (cancel, mut canceled) = watch::channel(false);
        {
            let mut active = self.active.lock().unwrap();
            if active.is_some() {
                return Err(in_progress);
            }
            *active = Some(cancel);
        }
        let _reset = ActiveOperation(&self.active);
        tokio::select! {
            biased;
            _ = canceled.changed() => Err(cancelled),
            result = operation => result,
        }
    }

    pub(crate) fn cancel(&self) {
        if let Some(cancel) = self.active.lock().unwrap().as_ref() {
            cancel.send_replace(true);
        }
    }
}

struct ActiveOperation<'a>(&'a Mutex<Option<watch::Sender<bool>>>);

impl Drop for ActiveOperation<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap() = None;
    }
}
