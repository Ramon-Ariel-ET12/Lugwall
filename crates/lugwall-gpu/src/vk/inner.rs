use super::*;

impl Inner {
    pub(crate) fn device(&self) -> &ash::Device {
        &self.device
    }

    pub(crate) fn check_lost(&self) -> Result<(), GpuError> {
        if self.lost.load(Ordering::SeqCst) {
            return Err(GpuError::DeviceLost);
        }
        Ok(())
    }

    pub(crate) fn mark_lost(&self) {
        self.lost.store(true, Ordering::SeqCst);
    }

    pub(crate) fn vk_error(&self, context: &str, e: vk::Result) -> GpuError {
        if e == vk::Result::ERROR_DEVICE_LOST {
            self.mark_lost();
            GpuError::DeviceLost
        } else {
            GpuError::Operation(format!("{context}: {e:?}"))
        }
    }

    pub(crate) fn try_reserve(&self, bytes: u64) -> bool {
        if bytes > MAX_GPU_ALLOCATION_BYTES {
            return false;
        }
        let mut current = self.allocated_bytes.load(Ordering::SeqCst);
        loop {
            let Some(next) = current.checked_add(bytes) else {
                return false;
            };
            if next > MAX_GPU_MEMORY_BYTES {
                return false;
            }
            match self.allocated_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }

    pub(crate) fn release(&self, bytes: u64) {
        let mut current = self.allocated_bytes.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_sub(bytes);
            match self.allocated_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
    }
}
