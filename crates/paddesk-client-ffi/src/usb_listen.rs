use std::{future::Future, sync::Mutex};

use tokio::sync::watch;

use crate::FfiError;

#[derive(Default)]
pub(crate) struct UsbListen {
    active: Mutex<Option<watch::Sender<bool>>>,
}

impl UsbListen {
    pub(crate) async fn wait<T>(
        &self,
        listen: impl Future<Output = Result<T, FfiError>>,
    ) -> Result<T, FfiError> {
        let (cancel, mut canceled) = watch::channel(false);
        {
            let mut active = self.active.lock().unwrap();
            if active.is_some() {
                return Err(FfiError::UsbListenInProgress);
            }
            *active = Some(cancel);
        }
        let _reset = ActiveListen(&self.active);
        tokio::select! {
            biased;
            _ = canceled.changed() => Err(FfiError::UsbListenCanceled),
            result = listen => result,
        }
    }

    pub(crate) fn cancel(&self) {
        if let Some(cancel) = self.active.lock().unwrap().as_ref() {
            cancel.send_replace(true);
        }
    }
}

struct ActiveListen<'a>(&'a Mutex<Option<watch::Sender<bool>>>);

impl Drop for ActiveListen<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap() = None;
    }
}
