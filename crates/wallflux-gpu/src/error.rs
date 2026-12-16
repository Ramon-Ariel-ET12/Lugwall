use thiserror::Error;

#[derive(Debug, Error)]
pub enum GpuError {
    #[error("Vulkan loader unavailable: {0}")]
    VulkanUnavailable(String),
    #[error("no hardware GPU available: {0}")]
    NoHardwareGpu(String),
    #[error("Vulkan initialization failed: {0}")]
    Init(String),
    #[error("GPU device lost")]
    DeviceLost,
    #[error("GPU operation failed: {0}")]
    Operation(String),
    #[error("invalid GPU input: {0}")]
    InvalidInput(String),
    #[error("DMA-BUF export is not supported by this GPU/driver: {0}")]
    DmaBufUnsupported(String),
}
