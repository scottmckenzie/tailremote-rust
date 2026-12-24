// Turns a captured BGRA picture into the NV12 the encoders take, on the graphics card.
// A port of the SDR path of TailRemote's DesktopColor.cpp.

use crate::display::multithread;
use crate::policy::without_paths;
use crate::sys::failed;
use std::ffi::c_void;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ, D3D11_CULL_NONE,
    D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FLOAT32_MAX, D3D11_RASTERIZER_DESC,
    D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_SAMPLER_DESC,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_IMMUTABLE, D3D11_USAGE_STAGING, D3D11_VIEWPORT, ID3D11Buffer, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11PixelShader, ID3D11RasterizerState,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::core::{PCSTR, s};

const SHADER: &str = include_str!("nv12.hlsl");

pub struct Converter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    lock: ID3D11Multithread,
    width: u32,
    height: u32,
    nv12: ID3D11Texture2D,
    luma: ID3D11RenderTargetView,
    chroma: ID3D11RenderTargetView,
    vertex: ID3D11VertexShader,
    luma_pixel: ID3D11PixelShader,
    chroma_pixel: ID3D11PixelShader,
    rasterizer: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
    size: ID3D11Buffer,
    /// For sources that a shader cannot read directly.
    readable: Option<ID3D11Texture2D>,
}

impl Converter {
    /// `width` and `height` are those of the result and must be even. A source of another size
    /// is scaled.
    pub fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self, String> {
        if !even(width, height) {
            return Err(format!("NV12 needs an even size, not {width}x{height}"));
        }
        let lock = multithread(device)?;
        // SAFETY: a plain call on a live interface.
        let context = unsafe { device.GetImmediateContext() }
            .map_err(|e| failed("GetImmediateContext", &e))?;

        let target = |bind| texture_desc(width, height, DXGI_FORMAT_NV12, bind);
        let both = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
        // Some drivers refuse NV12 with both uses; only drawing to it is needed.
        let nv12 = create_texture(device, &target(both))
            .or_else(|_| create_texture(device, &target(D3D11_BIND_RENDER_TARGET.0 as u32)))
            .map_err(|e| format!("NV12 target: {e}"))?;

        let vertex_code = compile("vsMain", s!("vsMain"), s!("vs_4_0"))?;
        let luma_code = compile("psY", s!("psY"), s!("ps_4_0"))?;
        let chroma_code = compile("psUV", s!("psUV"), s!("ps_4_0"))?;
        let mut vertex = None;
        // SAFETY: the code is what the compiler returned for this shader kind, and `vertex` is a
        // live local that receives an owned reference.
        unsafe { device.CreateVertexShader(bytes(&vertex_code), None, Some(&mut vertex)) }
            .map_err(|e| failed("CreateVertexShader", &e))?;
        let pixel = |code: &ID3DBlob| {
            let mut shader = None;
            // SAFETY: as for the vertex shader.
            unsafe { device.CreatePixelShader(bytes(code), None, Some(&mut shader)) }
                .map_err(|e| failed("CreatePixelShader", &e))?;
            shader.ok_or("CreatePixelShader gave no shader".to_string())
        };

        let rasterizer_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            ..Default::default()
        };
        let mut rasterizer = None;
        // SAFETY: both pointers are to live locals.
        unsafe { device.CreateRasterizerState(&rasterizer_desc, Some(&mut rasterizer)) }
            .map_err(|e| failed("CreateRasterizerState", &e))?;

        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: D3D11_FLOAT32_MAX,
            ..Default::default()
        };
        let mut sampler = None;
        // SAFETY: both pointers are to live locals.
        unsafe { device.CreateSamplerState(&sampler_desc, Some(&mut sampler)) }
            .map_err(|e| failed("CreateSamplerState", &e))?;

        // The shader's cbuffer: the size and two unused floats, 16 bytes.
        let constants = [width as f32, height as f32, 0.0, 0.0];
        let size_desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of_val(&constants) as u32,
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: constants.as_ptr().cast(),
            ..Default::default()
        };
        let mut size = None;
        // SAFETY: `data` points at `constants`, which is ByteWidth bytes long and lives past the
        // call; Direct3D copies it before returning.
        unsafe { device.CreateBuffer(&size_desc, Some(&data), Some(&mut size)) }
            .map_err(|e| failed("CreateBuffer", &e))?;

        Ok(Self {
            luma: plane(device, &nv12, DXGI_FORMAT_R8_UNORM)?,
            chroma: plane(device, &nv12, DXGI_FORMAT_R8G8_UNORM)?,
            vertex: vertex.ok_or("CreateVertexShader gave no shader")?,
            luma_pixel: pixel(&luma_code)?,
            chroma_pixel: pixel(&chroma_code)?,
            rasterizer: rasterizer.ok_or("CreateRasterizerState gave no state")?,
            sampler: sampler.ok_or("CreateSamplerState gave no state")?,
            size: size.ok_or("CreateBuffer gave no buffer")?,
            readable: None,
            device: device.clone(),
            context,
            lock,
            width,
            height,
            nv12,
        })
    }

    /// Queues the conversion and returns the result, which the next call overwrites. The source
    /// must belong to the same device and may be reused by the caller afterwards.
    pub fn convert(&mut self, source: &ID3D11Texture2D) -> Result<&ID3D11Texture2D, String> {
        let _drawing = Drawing::start(&self.lock);
        let view = self.view(source)?;
        let context = &self.context;
        // SAFETY: every object belongs to this context's device and is kept alive by `self` or
        // by `view`; the context takes its own references. No other thread can change the
        // context's state in between because `_drawing` holds Direct3D's lock.
        unsafe {
            context.IASetInputLayout(None);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex, None);
            context.RSSetState(&self.rasterizer);
            context.OMSetBlendState(None, None, u32::MAX);
            context.OMSetDepthStencilState(None, 0);
            context.PSSetConstantBuffers(0, Some(&[Some(self.size.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(view)]));
        }
        self.draw(&self.luma, &self.luma_pixel, self.width, self.height);
        self.draw(
            &self.chroma,
            &self.chroma_pixel,
            self.width / 2,
            self.height / 2,
        );
        // SAFETY: only clears bindings. The source goes back to the capture and the result is
        // copied from next, so neither may stay bound.
        unsafe {
            context.OMSetRenderTargets(None, None);
            context.PSSetShaderResources(0, Some(&[None]));
        }
        Ok(&self.nv12)
    }

    /// Fills one plane. The caller holds the lock and has set everything the planes share.
    fn draw(
        &self,
        target: &ID3D11RenderTargetView,
        shader: &ID3D11PixelShader,
        width: u32,
        height: u32,
    ) {
        let viewport = D3D11_VIEWPORT {
            Width: width as f32,
            Height: height as f32,
            MaxDepth: 1.0,
            ..Default::default()
        };
        // SAFETY: the target and shader belong to this context's device and `self` keeps them
        // alive. The vertex shader makes the three corners from their number, so no vertex
        // buffer is read.
        unsafe {
            self.context.RSSetViewports(Some(&[viewport]));
            self.context
                .OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            self.context.PSSetShader(shader, None);
            self.context.Draw(3, 0);
        }
    }

    /// A shader's view of the source, or of a copy when the source does not allow one. Views are
    /// not kept between frames: a captured texture must not be held on to after its frame.
    fn view(&mut self, source: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView, String> {
        let desc = describe(source);
        if desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 != 0 {
            return shader_view(&self.device, source);
        }
        let fits = |t: &ID3D11Texture2D| {
            let d = describe(t);
            (d.Width, d.Height, d.Format) == (desc.Width, desc.Height, desc.Format)
        };
        let copy = match self.readable.take().filter(fits) {
            Some(t) => t,
            None => {
                let bind = D3D11_BIND_SHADER_RESOURCE.0 as u32;
                create_texture(
                    &self.device,
                    &texture_desc(desc.Width, desc.Height, desc.Format, bind),
                )?
            }
        };
        // SAFETY: both textures belong to this device and have the same size and format, as
        // CopyResource requires.
        unsafe { self.context.CopyResource(&copy, source) };
        let view = shader_view(&self.device, &copy);
        self.readable = Some(copy);
        view
    }
}

/// Holds Direct3D's lock, so the drawing commands reach the context as one block.
struct Drawing(ID3D11Multithread);

impl Drawing {
    fn start(lock: &ID3D11Multithread) -> Self {
        // SAFETY: a plain call on a live interface. `drop` leaves again on this thread because
        // `convert` keeps the guard in a local variable.
        unsafe { lock.Enter() };
        Self(lock.clone())
    }
}

impl Drop for Drawing {
    fn drop(&mut self) {
        // SAFETY: balances the Enter in `start`.
        unsafe { self.0.Leave() };
    }
}

/// NV12 has one chroma sample for two by two pixels, so odd sizes do not exist.
pub(crate) fn even(width: u32, height: u32) -> bool {
    width > 0 && height > 0 && width.is_multiple_of(2) && height.is_multiple_of(2)
}

/// A plain texture: one level, one slice, for the graphics card only.
pub(crate) fn texture_desc(
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    bind: u32,
) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

/// An NV12 texture the processor can read.
pub(crate) fn staging_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, String> {
    let mut desc = texture_desc(width, height, DXGI_FORMAT_NV12, 0);
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    create_texture(device, &desc)
}

pub(crate) fn create_texture(
    device: &ID3D11Device,
    desc: &D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D, String> {
    let mut texture = None;
    // SAFETY: both pointers are to live values; `texture` receives an owned reference.
    unsafe { device.CreateTexture2D(desc, None, Some(&mut texture)) }
        .map_err(|e| failed("CreateTexture2D", &e))?;
    texture.ok_or("CreateTexture2D gave no texture".into())
}

pub(crate) fn describe(texture: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: the pointer is to a live local; the call only fills it.
    unsafe { texture.GetDesc(&mut desc) };
    desc
}

fn shader_view(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
) -> Result<ID3D11ShaderResourceView, String> {
    let mut view = None;
    // SAFETY: the texture belongs to this device and `view` is a live local. No description
    // means the whole texture in its own format.
    unsafe { device.CreateShaderResourceView(texture, None, Some(&mut view)) }
        .map_err(|e| failed("CreateShaderResourceView", &e))?;
    view.ok_or("CreateShaderResourceView gave no view".into())
}

/// A render target on one plane of an NV12 texture; the view's format chooses the plane.
fn plane(
    device: &ID3D11Device,
    nv12: &ID3D11Texture2D,
    format: DXGI_FORMAT,
) -> Result<ID3D11RenderTargetView, String> {
    let desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        ..Default::default()
    };
    let mut view = None;
    // SAFETY: the texture belongs to this device, the description names its dimension and level
    // 0, and `view` is a live local.
    unsafe { device.CreateRenderTargetView(nv12, Some(&desc), Some(&mut view)) }
        .map_err(|e| failed("CreateRenderTargetView", &e))?;
    view.ok_or("CreateRenderTargetView gave no view".into())
}

fn compile(name: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob, String> {
    let (mut code, mut errors) = (None, None);
    // SAFETY: the source is given with its length, the names are zero-terminated constants, and
    // the two results are live locals that receive owned references.
    let result = unsafe {
        D3DCompile(
            SHADER.as_ptr().cast::<c_void>(),
            SHADER.len(),
            s!("nv12.hlsl"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    match (result, code) {
        (Ok(()), Some(code)) => Ok(code),
        (Ok(()), None) => Err(format!("D3DCompile {name} gave no code")),
        (Err(e), _) => {
            let errors: Option<ID3DBlob> = errors;
            let text = errors.map_or(String::new(), |b| {
                String::from_utf8_lossy(bytes(&b)).into_owned()
            });
            // The compiler puts the current folder in front of the source's name.
            let text = without_paths(text.trim_end_matches(['\0', '\r', '\n']));
            Err(format!(
                "{}: {}",
                failed(&format!("D3DCompile {name}"), &e),
                text.replace('\n', "; ")
            ))
        }
    }
}

fn bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: a blob's memory has exactly this size, never changes and lives as long as the
    // blob, which the result borrows.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}
