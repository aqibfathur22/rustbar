// blur.rs — Direct2D Gaussian blur effect description for Windows.UI.Composition.
//
// Composition effect factories take any object implementing IGraphicsEffect + IGraphicsEffectSource
// + IGraphicsEffectD2D1Interop (what Win2D's GaussianBlurEffect is). Property values mirror Win2D's
// defaults, which is also what TranslucentTB's taskbar blur uses.
use std::sync::Mutex;

use windows::Foundation::{IPropertyValue, PropertyValue};
use windows::Graphics::Effects::{
    IGraphicsEffect, IGraphicsEffect_Impl, IGraphicsEffectSource, IGraphicsEffectSource_Impl,
};
use windows::Win32::Foundation::{E_BOUNDS, E_INVALIDARG};
use windows::Win32::Graphics::Direct2D::CLSID_D2D1GaussianBlur;
use windows::Win32::System::WinRT::Graphics::Direct2D::{
    GRAPHICS_EFFECT_PROPERTY_MAPPING, GRAPHICS_EFFECT_PROPERTY_MAPPING_DIRECT,
    IGraphicsEffectD2D1Interop, IGraphicsEffectD2D1Interop_Impl,
};
use windows_core::{GUID, HSTRING, Interface, PCWSTR, Result, implement};

const D2D1_GAUSSIANBLUR_OPTIMIZATION_BALANCED: u32 = 1;
const D2D1_BORDER_MODE_SOFT: u32 = 0;

#[implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
pub struct GaussianBlur {
    name: Mutex<HSTRING>,
    source: IGraphicsEffectSource,
    /// Standard deviation in DIPs (Win2D's `BlurAmount`).
    amount: f32,
}

impl GaussianBlur {
    pub fn new(source: IGraphicsEffectSource, amount: f32) -> GaussianBlur {
        GaussianBlur {
            name: Mutex::new(HSTRING::from("Blur")),
            source,
            amount,
        }
    }
}

impl IGraphicsEffect_Impl for GaussianBlur_Impl {
    fn Name(&self) -> Result<HSTRING> {
        Ok(self.name.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    fn SetName(&self, name: &HSTRING) -> Result<()> {
        *self.name.lock().unwrap_or_else(|e| e.into_inner()) = name.clone();
        Ok(())
    }
}

impl IGraphicsEffectSource_Impl for GaussianBlur_Impl {}

impl IGraphicsEffectD2D1Interop_Impl for GaussianBlur_Impl {
    fn GetEffectId(&self) -> Result<GUID> {
        Ok(CLSID_D2D1GaussianBlur)
    }

    fn GetNamedPropertyMapping(
        &self,
        name: &PCWSTR,
        index: *mut u32,
        mapping: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
    ) -> Result<()> {
        if index.is_null() || mapping.is_null() || name.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let name = unsafe { name.to_string() }.unwrap_or_default();
        // D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION / _OPTIMIZATION / _BORDER_MODE
        let i = match name.as_str() {
            "BlurAmount" => 0,
            "Optimization" => 1,
            "BorderMode" => 2,
            _ => return Err(E_INVALIDARG.into()),
        };
        unsafe {
            *index = i;
            *mapping = GRAPHICS_EFFECT_PROPERTY_MAPPING_DIRECT;
        }
        Ok(())
    }

    fn GetPropertyCount(&self) -> Result<u32> {
        Ok(3)
    }

    fn GetProperty(&self, index: u32) -> Result<IPropertyValue> {
        let value = match index {
            0 => PropertyValue::CreateSingle(self.amount)?,
            1 => PropertyValue::CreateUInt32(D2D1_GAUSSIANBLUR_OPTIMIZATION_BALANCED)?,
            2 => PropertyValue::CreateUInt32(D2D1_BORDER_MODE_SOFT)?,
            _ => return Err(E_BOUNDS.into()),
        };
        value.cast()
    }

    fn GetSource(&self, index: u32) -> Result<IGraphicsEffectSource> {
        if index == 0 {
            Ok(self.source.clone())
        } else {
            Err(E_BOUNDS.into())
        }
    }

    fn GetSourceCount(&self) -> Result<u32> {
        Ok(1)
    }
}

/// `GaussianBlur` as the interface composition expects.
pub fn effect(source: IGraphicsEffectSource, amount: f32) -> IGraphicsEffect {
    GaussianBlur::new(source, amount).into()
}
