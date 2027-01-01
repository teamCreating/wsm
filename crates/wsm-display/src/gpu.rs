//! Upload a CPU-composited frame to a flip-model swap chain. The upload
//! allocation and command allocator are reused only after a queue fence.
use std::mem::ManuallyDrop;
use windows::{
    Win32::{
        Foundation::{E_FAIL, E_OUTOFMEMORY, HANDLE, HWND},
        Graphics::{
            Direct3D::D3D_FEATURE_LEVEL_11_0,
            Direct3D12::*,
            Dxgi::{Common::*, *},
        },
    },
    core::{Interface, Result},
};

const FORMAT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;

pub(super) struct Presenter {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    chain: IDXGISwapChain3,
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    serial: u64,
    upload: ID3D12Resource,
    footprint: D3D12_SUBRESOURCE_FOOTPRINT,
}

fn buffer(
    device: &ID3D12Device,
    size: u64,
    heap: D3D12_HEAP_TYPE,
    state: D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut resource = None;
    unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES {
                Type: heap,
                CreationNodeMask: 1,
                VisibleNodeMask: 1,
                ..Default::default()
            },
            D3D12_HEAP_FLAG_NONE,
            &desc,
            state,
            None,
            &mut resource,
        )?;
    }
    resource.ok_or(E_FAIL.into())
}

fn transition(
    list: &ID3D12GraphicsCommandList,
    target: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) {
    let mut barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: ManuallyDrop::new(Some(target.clone())),
                Subresource: 0,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    };
    unsafe {
        list.ResourceBarrier(std::slice::from_ref(&barrier));
        // windows-rs models COM references in unions as ManuallyDrop.
        ManuallyDrop::drop(&mut (*barrier.Anonymous.Transition).pResource);
    }
}

impl Presenter {
    pub(super) fn new(hwnd: HWND, width: u32, height: u32) -> Result<Self> {
        Self::create(Some(hwnd), width, height)
    }

    pub(super) fn composition(panel: &dyn super::Panel, width: u32, height: u32) -> Result<Self> {
        let presenter = Self::create(None, width, height)?;
        if !panel.bind(presenter.chain.as_raw(), width, height) {
            return Err(E_FAIL.into());
        }
        Ok(presenter)
    }

    pub(super) fn device_removed(&self) -> bool {
        unsafe { self.device.GetDeviceRemovedReason().is_err() }
    }

    fn create(hwnd: Option<HWND>, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let mut device = None;
            if let Err(err) = D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device) {
                // DXGI composition swap chains do not support software adapters.
                if hwnd.is_none() {
                    return Err(err);
                }
                let warp: IDXGIAdapter = factory.EnumWarpAdapter()?;
                D3D12CreateDevice(&warp, D3D_FEATURE_LEVEL_11_0, &mut device)?;
            }
            let device: ID3D12Device = device.ok_or(E_FAIL)?;
            // The launcher's probe checks a minimum mode. Re-evaluate the
            // actual chain against this process's current DXGI budget after
            // Vulkan has allocated its own rendering resources.
            if hwnd.is_none()
                && let Ok(adapter) =
                    factory.EnumAdapterByLuid::<IDXGIAdapter3>(device.GetAdapterLuid())
            {
                let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                if adapter
                    .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info)
                    .is_ok()
                    && info.Budget != 0
                {
                    let surface = D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                        Width: width.into(),
                        Height: height,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: FORMAT,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                        ..Default::default()
                    };
                    let bytes = device
                        .GetResourceAllocationInfo(0, &[surface, surface])
                        .SizeInBytes;
                    if bytes > info.Budget.saturating_sub(info.CurrentUsage) {
                        return Err(E_OUTOFMEMORY.into());
                    }
                }
            }
            let queue: ID3D12CommandQueue =
                device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default())?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: FORMAT,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: if hwnd.is_some() {
                    DXGI_SWAP_EFFECT_FLIP_DISCARD
                } else {
                    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL
                },
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                ..Default::default()
            };
            let chain = if let Some(hwnd) = hwnd {
                let chain = factory.CreateSwapChainForHwnd(&queue, hwnd, &desc, None, None)?;
                factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
                chain
            } else {
                factory.CreateSwapChainForComposition(&queue, &desc, None)?
            }
            .cast()?;
            let alloc: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)?;
            list.Close()?;
            let fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let pitch = (width * 4).next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
            let footprint = D3D12_SUBRESOURCE_FOOTPRINT {
                Format: FORMAT,
                Width: width,
                Height: height,
                Depth: 1,
                RowPitch: pitch,
            };
            let upload = buffer(
                &device,
                u64::from(pitch) * u64::from(height),
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )?;
            Ok(Self {
                device,
                queue,
                chain,
                alloc,
                list,
                fence,
                serial: 0,
                upload,
                footprint,
            })
        }
    }

    // Caller has checked the guest layout. Neither IOSurface padding nor
    // trailing data after the last active row may be visible on the display.
    pub(super) fn present(
        &mut self,
        pixels: &[u8],
        stride: usize,
        readback: Option<&ID3D12Resource>,
    ) -> Result<()> {
        let pitch = self.footprint.RowPitch as usize;
        let row_bytes = self.footprint.Width as usize * 4;
        let rows = self.footprint.Height as usize;
        assert!(stride >= row_bytes && pixels.len() >= (rows - 1) * stride + row_bytes);
        unsafe {
            let mut ptr = std::ptr::null_mut();
            self.upload
                .Map(0, Some(&D3D12_RANGE::default()), Some(&mut ptr))?;
            if stride == row_bytes && pitch == row_bytes {
                std::ptr::copy_nonoverlapping(pixels.as_ptr(), ptr.cast::<u8>(), row_bytes * rows);
            } else {
                for row in 0..rows {
                    std::ptr::copy_nonoverlapping(
                        pixels.as_ptr().add(row * stride),
                        ptr.cast::<u8>().add(row * pitch),
                        row_bytes,
                    );
                }
            }
            self.upload.Unmap(0, None);
            let target: ID3D12Resource = self
                .chain
                .GetBuffer(self.chain.GetCurrentBackBufferIndex())?;
            self.alloc.Reset()?;
            self.list.Reset(&self.alloc, None)?;
            transition(
                &self.list,
                &target,
                D3D12_RESOURCE_STATE_PRESENT,
                D3D12_RESOURCE_STATE_COPY_DEST,
            );
            let mut texture = D3D12_TEXTURE_COPY_LOCATION {
                pResource: ManuallyDrop::new(Some(target.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: 0,
                },
            };
            let mut staging = D3D12_TEXTURE_COPY_LOCATION {
                pResource: ManuallyDrop::new(Some(self.upload.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: self.footprint,
                    },
                },
            };
            self.list
                .CopyTextureRegion(&texture, 0, 0, 0, &staging, None);
            let mut state = D3D12_RESOURCE_STATE_COPY_DEST;
            if let Some(dest) = readback {
                transition(&self.list, &target, state, D3D12_RESOURCE_STATE_COPY_SOURCE);
                state = D3D12_RESOURCE_STATE_COPY_SOURCE;
                *staging.pResource = Some(dest.clone());
                self.list
                    .CopyTextureRegion(&staging, 0, 0, 0, &texture, None);
            }
            ManuallyDrop::drop(&mut staging.pResource);
            ManuallyDrop::drop(&mut texture.pResource);
            transition(&self.list, &target, state, D3D12_RESOURCE_STATE_PRESENT);
            self.list.Close()?;
            self.queue.ExecuteCommandLists(&[Some(self.list.cast()?)]);
            self.serial += 1;
            self.queue.Signal(&self.fence, self.serial)?;
            // D3D12 specifies a synchronous wait for a null event handle.
            self.fence
                .SetEventOnCompletion(self.serial, HANDLE::default())?;
            self.device.GetDeviceRemovedReason()?;
            self.chain.Present(1, DXGI_PRESENT(0)).ok()
        }
    }

    #[cfg(test)]
    pub(super) fn present_and_read(&mut self, pixels: &[u8], stride: usize) -> Result<Vec<u8>> {
        let pitch = self.footprint.RowPitch as usize;
        let row_bytes = self.footprint.Width as usize * 4;
        let size = pitch * self.footprint.Height as usize;
        let output = buffer(
            &self.device,
            size as u64,
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;
        self.present(pixels, stride, Some(&output))?;
        unsafe {
            let mut ptr = std::ptr::null_mut();
            output.Map(0, None, Some(&mut ptr))?;
            let mut image = Vec::new();
            for row in 0..self.footprint.Height as usize {
                image.extend_from_slice(std::slice::from_raw_parts(
                    ptr.cast::<u8>().add(row * pitch),
                    row_bytes,
                ));
            }
            output.Unmap(0, Some(&D3D12_RANGE::default()));
            Ok(image)
        }
    }
}
