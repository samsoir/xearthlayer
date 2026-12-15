//! Texture encoding configuration.

use crate::dds::DdsFormat;

/// Configuration for texture encoding.
///
/// Groups all parameters needed to configure a texture encoder,
/// providing sensible defaults while allowing customization.
///
/// # Mipmap levels
///
/// There is no setting for them: the encoder emits the full chain, derived
/// from the texture dimensions at encode time (13 levels for 4096×4096, down
/// to 1×1). A truncated chain makes X-Plane clamp sampling at the last
/// declared level, which undersamples sloped terrain at grazing angles and
/// shows up as banding along contour lines.
///
/// # Example
///
/// ```
/// use xearthlayer::config::TextureConfig;
/// use xearthlayer::dds::DdsFormat;
///
/// // Using defaults (BC1 format, full mipmap chain)
/// let config = TextureConfig::default();
/// assert_eq!(config.format(), DdsFormat::BC1);
///
/// // Custom configuration
/// let config = TextureConfig::new(DdsFormat::BC1);
/// assert_eq!(config.format(), DdsFormat::BC1);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextureConfig {
    /// DDS compression format (only BC1 is supported, #395)
    format: DdsFormat,
    /// Compressor backend: "software", "ispc", or "gpu"
    compressor: String,
    /// GPU device selector: "integrated", "discrete", or adapter name substring
    gpu_device: String,
}

impl TextureConfig {
    /// Create a new texture configuration with the specified format.
    ///
    pub fn new(format: DdsFormat) -> Self {
        Self {
            format,
            compressor: crate::config::defaults::DEFAULT_COMPRESSOR.to_string(),
            gpu_device: crate::config::defaults::DEFAULT_GPU_DEVICE.to_string(),
        }
    }

    /// Get the DDS compression format.
    pub fn format(&self) -> DdsFormat {
        self.format
    }

    /// Set the compressor backend.
    pub fn with_compressor(mut self, compressor: String) -> Self {
        self.compressor = compressor;
        self
    }

    /// Set the GPU device selector.
    pub fn with_gpu_device(mut self, gpu_device: String) -> Self {
        self.gpu_device = gpu_device;
        self
    }

    /// Get the compressor backend.
    pub fn compressor(&self) -> &str {
        &self.compressor
    }

    /// Get the GPU device selector.
    pub fn gpu_device(&self) -> &str {
        &self.gpu_device
    }
}

impl Default for TextureConfig {
    fn default() -> Self {
        Self {
            format: DdsFormat::BC1,
            compressor: crate::config::defaults::DEFAULT_COMPRESSOR.to_string(),
            gpu_device: crate::config::defaults::DEFAULT_GPU_DEVICE.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = TextureConfig::default();
        assert_eq!(config.format(), DdsFormat::BC1);
    }

    #[test]
    fn test_new_with_format() {
        let config = TextureConfig::new(DdsFormat::BC3);
        assert_eq!(config.format(), DdsFormat::BC3);
    }

    #[test]
    fn test_with_format() {
        let config = TextureConfig::new(DdsFormat::BC1);
        assert_eq!(config.format(), DdsFormat::BC1);
    }

    #[test]
    fn test_builder_chain() {
        let config = TextureConfig::new(DdsFormat::BC3);
        assert_eq!(config.format(), DdsFormat::BC3);
    }

    #[test]
    fn test_clone_semantics() {
        let config1 = TextureConfig::new(DdsFormat::BC1);
        let config2 = config1.clone();
        assert_eq!(config1.format(), config2.format());
    }

    #[test]
    fn test_equality() {
        let config1 = TextureConfig::new(DdsFormat::BC1);
        let config2 = TextureConfig::new(DdsFormat::BC1);
        let config3 = TextureConfig::new(DdsFormat::BC3);

        assert_eq!(config1, config2);
        assert_ne!(config1, config3);
    }

    #[test]
    fn test_debug_impl() {
        let config = TextureConfig::new(DdsFormat::BC1);
        let debug_str = format!("{:?}", config);
        assert!(debug_str.contains("TextureConfig"));
        assert!(debug_str.contains("BC1"));
    }

    #[test]
    fn test_texture_config_compressor_default() {
        let config = TextureConfig::default();
        assert_eq!(config.compressor(), "ispc");
        assert_eq!(config.gpu_device(), "integrated");
    }

    #[test]
    fn test_texture_config_with_compressor() {
        let config = TextureConfig::default()
            .with_compressor("gpu".to_string())
            .with_gpu_device("Radeon".to_string());
        assert_eq!(config.compressor(), "gpu");
        assert_eq!(config.gpu_device(), "Radeon");
    }
}
