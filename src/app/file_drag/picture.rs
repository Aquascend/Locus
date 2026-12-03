use crate::{chrome::Palette, list, model::Entry};
use std::ptr::null_mut;
use windows::{
    core::Interface,
    Win32::{
        Foundation::{COLORREF, POINT, SIZE},
        Graphics::Gdi::HBITMAP,
        System::Com::{CoCreateInstance, IDataObject, CLSCTX_INPROC_SERVER},
        UI::Shell::{
            CLSID_DragDropHelper, IDragSourceHelper, IDragSourceHelper2,
            DSH_ALLOWDROPDESCRIPTIONTEXT, SHDRAGIMAGE,
        },
    },
};
use windows_sys::Win32::{
    Foundation::{HWND, RECT, SIZE as NativeSize},
    Graphics::Gdi::*,
    UI::{
        Controls::{ImageList_GetIcon, ILD_TRANSPARENT, LVM_GETIMAGELIST, LVSIL_SMALL},
        HiDpi::GetDpiForWindow,
        WindowsAndMessaging::{
            DestroyIcon, DrawIconEx, LoadIconW, SendMessageW, DI_NORMAL, IDI_APPLICATION,
            WM_GETFONT,
        },
    },
};

pub(in crate::app) struct DragPicture {
    name: String,
    directory: bool,
    count: usize,
    icon: i32,
    dark: bool,
}

impl DragPicture {
    pub(in crate::app) fn new(list: HWND, entry: &Entry, count: usize, dark: bool) -> Self {
        Self {
            name: entry.name.clone(),
            directory: entry.directory,
            count,
            icon: list::cached_icon(list, entry),
            dark,
        }
    }

    // SHDoDragDrop can still provide its own image when a system visual effect
    // or a bitmap resource is unavailable. The transfer does not depend on this.
    pub(super) unsafe fn attach(&self, list: HWND, data: &IDataObject) {
        let dpi = GetDpiForWindow(list).max(96);
        let font = SendMessageW(list, WM_GETFONT, 0, 0) as HFONT;
        self.attach_at_dpi(list, dpi, font, data);
    }

    unsafe fn attach_at_dpi(&self, list: HWND, dpi: u32, font: HFONT, data: &IDataObject) {
        let Ok(helper): windows::core::Result<IDragSourceHelper> =
            CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER)
        else {
            return;
        };
        if let Ok(helper2) = helper.cast::<IDragSourceHelper2>() {
            let _ = helper2.SetFlags(DSH_ALLOWDROPDESCRIPTIONTEXT.0 as u32);
        }
        if let Some(image) = self.bitmap(list, dpi, font) {
            // The Shell takes the HBITMAP on success.
            if helper.InitializeFromBitmap(&image, data).is_err() {
                DeleteObject(image.hbmpDragImage.0);
            }
        }
    }

    unsafe fn bitmap(&self, list: HWND, dpi: u32, font: HFONT) -> Option<SHDRAGIMAGE> {
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return None;
        }
        if !font.is_null() {
            SelectObject(dc, font);
        }
        let px = |dip: i32| (dip * dpi as i32 + 48) / 96;
        let measure = |s: &[u16]| {
            let mut size = NativeSize::default();
            GetTextExtentPoint32W(dc, s.as_ptr(), s.len() as i32, &mut size);
            size.cx
        };
        let name: Vec<_> = self.name.encode_utf16().collect();
        let name_width = measure(&name);
        let preferred_width = name_width.clamp(px(36), px(196)) + px(2);
        // The Shell fades the whole drag image toward transparency as soon as
        // either dimension exceeds 300 physical pixels. Keep the user's font
        // size and wrap the layout instead of scaling down the final bitmap.
        const SHELL_LIMIT: i32 = 300;
        let left = px(12).min(16);
        let top = px(18).min(24);
        let inset = px(10).min(16);
        let gap = px(7).min(10);
        let icon_size = px(22).min(56);
        let mut count: Vec<_> = format!("{} 项", self.count).encode_utf16().collect();
        let badge_padding = px(14).min(22);
        let mut badge_width = if self.count > 1 {
            measure(&count) + badge_padding
        } else {
            0
        };
        if left + 2 * inset + icon_size + gap + badge_width > SHELL_LIMIT {
            count = self.count.to_string().encode_utf16().collect();
            badge_width = measure(&count) + badge_padding;
        }
        let mut metrics = TEXTMETRICW::default();
        GetTextMetricsW(dc, &mut metrics);
        let line_height = metrics.tmHeight.max(px(14));
        let row_height = (icon_size + 2 * px(8).min(12)).max(line_height + px(6).min(14));
        let icon_x = left + inset;
        let row_text_x = icon_x + icon_size + gap;
        let badge_space = if badge_width > 0 {
            badge_width + gap
        } else {
            0
        };
        let available = SHELL_LIMIT - row_text_x - inset - badge_space;
        let stacked = available < preferred_width.min(px(96));
        let (width, height, mut label) = if stacked {
            let text_width = preferred_width.min(SHELL_LIMIT - icon_x - inset);
            let header_width = icon_size + badge_space;
            let width = (icon_x + text_width.max(header_width) + inset).min(SHELL_LIMIT);
            let height = (top + row_height + line_height + inset).min(SHELL_LIMIT);
            (
                width,
                height,
                RECT {
                    left: icon_x,
                    top: top + row_height,
                    right: width - inset,
                    bottom: height - inset,
                },
            )
        } else {
            let text_width = preferred_width.min(available);
            let width = row_text_x + text_width + badge_space + inset;
            let height = top + row_height;
            (
                width,
                height,
                RECT {
                    left: row_text_x,
                    top,
                    right: row_text_x + text_width,
                    bottom: height,
                },
            )
        };
        let text_width = label.right - label.left;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() {
            DeleteDC(dc);
            return None;
        }
        let original = SelectObject(dc, bitmap);
        SelectObject(dc, GetStockObject(DC_PEN));
        let brush = GetStockObject(DC_BRUSH);
        SelectObject(dc, brush);
        const KEY: u32 = 0x00ff00ff;
        SetDCBrushColor(dc, KEY);
        FillRect(
            dc,
            &RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            },
            brush,
        );
        let colors = Palette::new(self.dark);
        SetDCPenColor(dc, colors.border);
        SetDCBrushColor(dc, colors.surface);
        RoundRect(dc, left, top, width, height, px(14), px(14));

        // Reuse the file-type image already cached for this list, including virtual archive rows.
        let images = SendMessageW(list, LVM_GETIMAGELIST, LVSIL_SMALL as _, 0);
        let cached = if images != 0 && self.icon >= 0 {
            ImageList_GetIcon(images, self.icon, ILD_TRANSPARENT)
        } else {
            null_mut()
        };
        let icon = if cached.is_null() {
            LoadIconW(null_mut(), IDI_APPLICATION)
        } else {
            cached
        };
        DrawIconEx(
            dc,
            icon_x,
            top + (row_height - icon_size) / 2,
            icon,
            icon_size,
            icon_size,
            0,
            null_mut(),
            DI_NORMAL,
        );
        if !cached.is_null() {
            DestroyIcon(cached);
        }
        SetBkMode(dc, TRANSPARENT as _);
        let flags = DT_NOPREFIX | DT_SINGLELINE | DT_VCENTER;
        SetTextColor(dc, colors.ink);
        let extension = if !self.directory && name_width > text_width {
            clipped_extension(&name).and_then(|start| {
                let suffix_width = measure(&name[start..]);
                // An unusually long suffix should not crowd the entire name out.
                (suffix_width <= text_width - measure(&[0x2026]) - px(4))
                    .then_some((start, suffix_width))
            })
        } else {
            None
        };
        let stem = if let Some((start, suffix_width)) = extension {
            let mut suffix = RECT {
                left: label.right - suffix_width,
                ..label
            };
            label.right = suffix.left;
            DrawTextW(
                dc,
                name[start..].as_ptr(),
                (name.len() - start) as i32,
                &mut suffix,
                flags,
            );
            &name[..start]
        } else {
            name.as_slice()
        };
        DrawTextW(
            dc,
            stem.as_ptr(),
            stem.len() as i32,
            &mut label,
            flags | DT_END_ELLIPSIS,
        );
        if badge_width > 0 {
            let mut badge = RECT {
                left: width - inset - badge_width,
                right: width - inset,
                top: top + (row_height - line_height - px(4)) / 2,
                bottom: top + (row_height + line_height + px(4)) / 2,
            };
            SetDCPenColor(dc, colors.tint);
            SetDCBrushColor(dc, colors.tint);
            RoundRect(
                dc,
                badge.left,
                badge.top,
                badge.right,
                badge.bottom,
                px(12),
                px(12),
            );
            SetTextColor(dc, colors.accent);
            DrawTextW(
                dc,
                count.as_ptr(),
                count.len() as i32,
                &mut badge,
                flags | DT_CENTER,
            );
        }
        SelectObject(dc, original);
        GdiFlush();
        DeleteDC(dc);
        // GDI drawing does not preserve the DIB's alpha byte. Supply straight
        // alpha to the Shell with transparent cursor space and rounded corners.
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (width * height) as usize);
        for pixel in pixels {
            *pixel = if *pixel & 0xffffff == KEY {
                0
            } else {
                *pixel | 0xff000000
            };
        }
        Some(SHDRAGIMAGE {
            sizeDragImage: SIZE {
                cx: width,
                cy: height,
            },
            ptOffset: POINT::default(),
            hbmpDragImage: HBITMAP(bitmap),
            crColorKey: COLORREF(u32::MAX),
        })
    }
}

fn clipped_extension(name: &[u16]) -> Option<usize> {
    let dot = name.iter().rposition(|&ch| ch == b'.' as u16)?;
    (dot != 0 && dot + 1 < name.len()).then_some(dot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::file_drag::{archive_data, format, read_global};
    use std::sync::Mutex;
    use windows::Win32::System::{
        DataExchange::RegisterClipboardFormatW,
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        Ole::{OleInitialize, OleUninitialize, CF_HDROP},
    };

    // The Shell drag image helper expects one interactive drag at a time.
    static SHELL_DRAG_IMAGE: Mutex<()> = Mutex::new(());

    #[test]
    fn long_file_names_still_display_the_extension_at_the_width_limit() {
        unsafe fn pixels(name: String, directory: bool) -> Vec<u32> {
            let picture = DragPicture {
                name,
                directory,
                count: 2,
                dark: false,
                icon: -1,
            };
            let image = picture.bitmap(null_mut(), 96, null_mut()).unwrap();
            let mut bitmap = BITMAP::default();
            let handle = image.hbmpDragImage.0;
            assert_ne!(
                GetObjectW(
                    handle,
                    size_of::<BITMAP>() as _,
                    (&mut bitmap as *mut BITMAP).cast()
                ),
                0
            );
            let data = std::slice::from_raw_parts(
                bitmap.bmBits.cast::<u32>(),
                (bitmap.bmWidth * bitmap.bmHeight) as usize,
            )
            .to_vec();
            DeleteObject(handle);
            data
        }
        let stem = "非常长的文件名".repeat(25);
        unsafe {
            assert_ne!(
                pixels(format!("{stem}.pdf"), false),
                pixels(format!("{stem}.zip"), false)
            );
            assert_eq!(
                pixels(format!("{stem}.pdf"), true),
                pixels(format!("{stem}.zip"), true)
            );
        }
    }

    #[test]
    fn single_and_multiple_files_publish_their_image_without_requesting_archive_contents() {
        let _drag = SHELL_DRAG_IMAGE.lock().unwrap();
        unsafe {
            OleInitialize(None).unwrap();
            let file = std::env::temp_dir().join("locus-drag-preview-missing.zip");
            let id = RegisterClipboardFormatW(windows::core::w!("DragImageBits")) as u16;
            let mut single_size = 0;
            for (count, dark) in [(1, false), (3, true)] {
                let data = archive_data(file.clone(), vec![file.join("手册.pdf")]).unwrap();
                let picture = DragPicture {
                    name: "手册.pdf".into(),
                    directory: false,
                    count,
                    dark,
                    icon: -1,
                };
                picture.attach(null_mut(), &data);
                let bytes = read_global(&data, id, |h| Some(GlobalSize(h))).unwrap();
                // The multi-selection count is part of the bitmap and adds horizontal space.
                assert!(bytes > single_size);
                assert_eq!(
                    data.QueryGetData(&format(CF_HDROP.0)),
                    windows::Win32::Foundation::S_OK
                );
                single_size = bytes;
            }
            OleUninitialize();
        }
    }

    #[test]
    fn shell_keeps_the_far_edge_opaque_for_long_selections_at_high_dpi() {
        let _drag = SHELL_DRAG_IMAGE.lock().unwrap();
        unsafe {
            OleInitialize(None).unwrap();
            let file = std::env::temp_dir().join("locus-drag-preview-missing.zip");
            let id = RegisterClipboardFormatW(windows::core::w!("DragImageBits")) as u16;
            for dpi in [96, 120, 144, 192, 288, 480] {
                let fonts = crate::chrome::Fonts::new(dpi);
                for count in [1, 125] {
                    let data = archive_data(file.clone(), vec![file.join("手册.pdf")]).unwrap();
                    let picture = DragPicture {
                        name: format!("{}.pdf", "文档".repeat(70)),
                        directory: false,
                        count,
                        dark: true,
                        icon: -1,
                    };
                    picture.attach_at_dpi(null_mut(), dpi, fonts.body, &data);
                    let (width, height, near, far) = read_global(&data, id, |h| {
                        let size = GlobalSize(h);
                        let ptr = GlobalLock(h).cast::<u8>();
                        if ptr.is_null() {
                            return None;
                        }
                        let raw = std::slice::from_raw_parts(ptr, size);
                        let width = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
                        let height = u32::from_le_bytes(raw[4..8].try_into().unwrap()) as usize;
                        let pixels = &raw[size - width * height * 4..];
                        let alpha = |x: usize| {
                            (0..height)
                                .map(|y| pixels[(y * width + x) * 4 + 3])
                                .max()
                                .unwrap()
                        };
                        let sample = (width, height, alpha(width / 2), alpha(width - 6));
                        let _ = GlobalUnlock(h);
                        Some(sample)
                    })
                    .unwrap();
                    assert!(
                        width <= 300 && height <= 300,
                        "{dpi} dpi, {count} files: {width}×{height}"
                    );
                    assert!(
                        near >= 150 && near == far,
                        "Shell faded the right edge at {dpi} dpi: {near} vs {far}"
                    );
                }
            }
            OleUninitialize();
        }
    }
}
