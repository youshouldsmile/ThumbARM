// ThumbARMProvider.cpp
// Native Windows 11 ARM64 Shell Thumbnail Provider (IThumbnailProvider)
// Part of ThumbARM (https://github.com/youshouldsmile/ThumbARM) — MIT License
//
// 3-Tier Engine:
//   Tier 1 (~4-15 ms, in-process WIC, zero process spawn):
//     Extracts embedded preview images from ISO BMFF / QuickTime containers:
//     - Panasonic Lumix (moov -> udta -> PANA HD JPEG + tkhd rotation)
//     - Camera/QuickTime embedded thumbnails (moov -> udta -> THM / thmb)
//     - Standard MP4/M4V/MOV cover art (moov -> udta -> meta -> ilst -> covr -> data)
//
//   Tier 2 (~15-40 ms, in-process Windows Media Foundation GPU decode):
//     Delegates standard 8-bit / 4:2:0 video formats to Windows' built-in
//     hardware-accelerated video thumbnail provider ({9DBD2C50-62AD-11D0-B806-00C04FD706EC}).
//
//   Tier 3 (Universal fallback):
//     Uses local ARM64 FFmpeg in a crash-isolated child process with a strict timeout
//     for ProRes, non-Panasonic 10-bit 4:2:2, MXF, DNxHD, exotic MKV, etc.

#define UNICODE
#define _UNICODE
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX

#include <windows.h>
#include <shlwapi.h>
#include <shobjidl.h>
#include <thumbcache.h>
#include <propsys.h>
#include <wincodec.h>
#include <new>
#include <string>
#include <vector>
#include <atomic>
#include <algorithm>
#include <cstdint>
#include <cstring>

#pragma comment(lib, "ole32.lib")
#pragma comment(lib, "gdi32.lib")
#pragma comment(lib, "user32.lib")
#pragma comment(lib, "shlwapi.lib")
#pragma comment(lib, "advapi32.lib")
#pragma comment(lib, "shell32.lib")
#pragma comment(lib, "windowscodecs.lib")

// ThumbARM COM CLSID: {B7A4F2C1-8D3E-4A91-9C24-6E5F8A1B3D09}
static const CLSID CLSID_ThumbARMProvider = {
    0xb7a4f2c1, 0x8d3e, 0x4a91, { 0x9c, 0x24, 0x6e, 0x5f, 0x8a, 0x1b, 0x3d, 0x09 }
};

// Built-in Windows Video Thumbnail Handler (Media Foundation):
// {9DBD2C50-62AD-11D0-B806-00C04FD706EC}
static const CLSID CLSID_WindowsVideoThumb = {
    0x9dbd2c50, 0x62ad, 0x11d0, { 0xb8, 0x06, 0x00, 0xc0, 0x4f, 0xd7, 0x06, 0xec }
};

static const wchar_t* kConfigRegPath = L"Software\\ThumbARM";

static HINSTANCE g_hInst = nullptr;
static std::atomic<long> g_cDllRef{ 0 };

namespace {

template <typename T>
struct ComPtr {
    T* ptr = nullptr;
    ComPtr() = default;
    ~ComPtr() { Reset(); }
    ComPtr(const ComPtr&) = delete;
    ComPtr& operator=(const ComPtr&) = delete;
    void Reset() {
        if (ptr) {
            ptr->Release();
            ptr = nullptr;
        }
    }
    T** operator&() {
        Reset();
        return &ptr;
    }
    T* operator->() const { return ptr; }
    explicit operator bool() const { return ptr != nullptr; }
};

struct ProviderConfig {
    bool enableTier1 = true;
    bool enableTier2 = true;
    bool enableTier3 = true;
    uint32_t seekSeconds = 1;
    std::wstring ffmpegPath;
};

std::wstring ReadRegistryString(HKEY root, const wchar_t* subKey, const wchar_t* valueName) {
    HKEY hKey = nullptr;
    if (RegOpenKeyExW(root, subKey, 0, KEY_READ, &hKey) != ERROR_SUCCESS) {
        return L"";
    }
    DWORD type = 0;
    DWORD bytes = 0;
    std::wstring result;
    if (RegQueryValueExW(hKey, valueName, nullptr, &type, nullptr, &bytes) == ERROR_SUCCESS &&
        (type == REG_SZ || type == REG_EXPAND_SZ) && bytes >= sizeof(wchar_t) && bytes <= 65536) {
        std::vector<wchar_t> buf(bytes / sizeof(wchar_t) + 1, 0);
        if (RegQueryValueExW(hKey, valueName, nullptr, &type, reinterpret_cast<LPBYTE>(buf.data()), &bytes) == ERROR_SUCCESS) {
            if (type == REG_EXPAND_SZ) {
                DWORD needed = ExpandEnvironmentStringsW(buf.data(), nullptr, 0);
                if (needed > 0 && needed <= 32768) {
                    std::vector<wchar_t> exp(needed + 1, 0);
                    if (ExpandEnvironmentStringsW(buf.data(), exp.data(), needed) > 0) {
                        result = exp.data();
                    }
                }
            } else {
                result = buf.data();
            }
        }
    }
    RegCloseKey(hKey);
    return result;
}

DWORD ReadRegistryDword(HKEY root, const wchar_t* subKey, const wchar_t* valueName, DWORD defaultVal) {
    HKEY hKey = nullptr;
    if (RegOpenKeyExW(root, subKey, 0, KEY_READ, &hKey) != ERROR_SUCCESS) {
        return defaultVal;
    }
    DWORD type = 0;
    DWORD val = defaultVal;
    DWORD bytes = sizeof(val);
    if (RegQueryValueExW(hKey, valueName, nullptr, &type, reinterpret_cast<LPBYTE>(&val), &bytes) != ERROR_SUCCESS ||
        type != REG_DWORD) {
        val = defaultVal;
    }
    RegCloseKey(hKey);
    return val;
}

bool FileExists(const std::wstring& path) {
    if (path.empty()) return false;
    DWORD attrs = GetFileAttributesW(path.c_str());
    return (attrs != INVALID_FILE_ATTRIBUTES) && !(attrs & FILE_ATTRIBUTE_DIRECTORY);
}

std::wstring ResolveFFmpegPath(const std::wstring& configured) {
    if (FileExists(configured)) return configured;

    // Alongside DLL or inside sibling ffmpeg\bin folder
    wchar_t modPath[MAX_PATH] = {};
    if (g_hInst && GetModuleFileNameW(g_hInst, modPath, MAX_PATH) > 0) {
        std::wstring dir(modPath);
        size_t slash = dir.find_last_of(L"\\/");
        if (slash != std::wstring::npos) {
            std::wstring base = dir.substr(0, slash + 1);
            std::wstring candidates[] = {
                base + L"ffmpeg.exe",
                base + L"ffmpeg\\ffmpeg.exe",
                base + L"ffmpeg\\bin\\ffmpeg.exe"
            };
            for (const auto& c : candidates) {
                if (FileExists(c)) return c;
            }
        }
    }

    // Search system/user PATH
    wchar_t foundPath[MAX_PATH] = {};
    DWORD len = SearchPathW(nullptr, L"ffmpeg.exe", nullptr, MAX_PATH, foundPath, nullptr);
    if (len > 0 && len < MAX_PATH && FileExists(foundPath)) {
        return std::wstring(foundPath);
    }
    return L"";
}

ProviderConfig LoadConfig() {
    ProviderConfig cfg;
    cfg.enableTier1 = ReadRegistryDword(HKEY_CURRENT_USER, kConfigRegPath, L"EnableTier1", 1) != 0;
    cfg.enableTier2 = ReadRegistryDword(HKEY_CURRENT_USER, kConfigRegPath, L"EnableTier2", 1) != 0;
    cfg.enableTier3 = ReadRegistryDword(HKEY_CURRENT_USER, kConfigRegPath, L"EnableTier3", 1) != 0;
    DWORD seek = ReadRegistryDword(HKEY_CURRENT_USER, kConfigRegPath, L"SeekSeconds", 1);
    cfg.seekSeconds = std::min<uint32_t>(seek, 60);
    cfg.ffmpegPath = ReadRegistryString(HKEY_CURRENT_USER, kConfigRegPath, L"FFmpegPath");
    return cfg;
}

// ---- Big-Endian & Safe ISO BMFF Atom Helpers ----

uint32_t ReadBE32(const uint8_t* p) {
    return (static_cast<uint32_t>(p[0]) << 24) |
           (static_cast<uint32_t>(p[1]) << 16) |
           (static_cast<uint32_t>(p[2]) << 8)  |
           static_cast<uint32_t>(p[3]);
}

uint64_t ReadBE64(const uint8_t* p) {
    uint64_t v = 0;
    for (int i = 0; i < 8; ++i) {
        v = (v << 8) | p[i];
    }
    return v;
}

bool FileReadAt(HANDLE hFile, uint64_t offset, void* buf, DWORD bytesToRead, DWORD* bytesReadOut = nullptr) {
    LARGE_INTEGER li{};
    li.QuadPart = static_cast<LONGLONG>(offset);
    if (!SetFilePointerEx(hFile, li, nullptr, FILE_BEGIN)) {
        return false;
    }
    DWORD got = 0;
    if (!ReadFile(hFile, buf, bytesToRead, &got, nullptr)) {
        return false;
    }
    if (bytesReadOut) *bytesReadOut = got;
    return got == bytesToRead;
}

bool FindAtom(HANDLE hFile, uint64_t start, uint64_t end, const char target[4],
              uint64_t& payloadStart, uint64_t& atomEnd) {
    if (start >= end) return false;
    uint64_t pos = start;
    uint8_t hdr[16];
    int safetyCount = 0;
    while (pos <= end && end - pos >= 8 && ++safetyCount < 256) {
        DWORD got = 0;
        DWORD toRead = (end - pos >= 16) ? 16 : 8;
        if (!FileReadAt(hFile, pos, hdr, toRead, &got) || got < 8) {
            return false;
        }
        uint32_t sz32 = ReadBE32(hdr);
        uint64_t hdrLen = 8;
        uint64_t sz = 0;
        if (sz32 == 1) {
            if (got < 16) return false;
            sz = ReadBE64(hdr + 8);
            hdrLen = 16;
        } else if (sz32 == 0) {
            sz = end - pos;
        } else {
            sz = sz32;
        }
        if (sz < hdrLen || sz > end - pos) {
            return false;
        }
        if (std::memcmp(hdr + 4, target, 4) == 0) {
            payloadStart = pos + hdrLen;
            atomEnd = pos + sz;
            return true;
        }
        pos += sz;
    }
    return false;
}

WICBitmapTransformOptions ReadVideoRotationFromMoov(HANDLE hFile, uint64_t moovStart, uint64_t moovEnd) {
    uint64_t pos = moovStart;
    uint8_t hdr[16];
    int safetyCount = 0;

    while (pos <= moovEnd && moovEnd - pos >= 8 && ++safetyCount < 64) {
        DWORD got = 0;
        DWORD toRead = (moovEnd - pos >= 16) ? 16 : 8;
        if (!FileReadAt(hFile, pos, hdr, toRead, &got) || got < 8) break;
        uint32_t sz32 = ReadBE32(hdr);
        uint64_t hdrLen = 8;
        uint64_t sz = 0;
        if (sz32 == 1) {
            if (got < 16) break;
            sz = ReadBE64(hdr + 8);
            hdrLen = 16;
        } else if (sz32 == 0) {
            sz = moovEnd - pos;
        } else {
            sz = sz32;
        }
        if (sz < hdrLen || sz > moovEnd - pos) break;

        if (std::memcmp(hdr + 4, "trak", 4) == 0) {
            uint64_t tkStart = 0, tkEnd = 0;
            if (FindAtom(hFile, pos + hdrLen, pos + sz, "tkhd", tkStart, tkEnd) &&
                tkEnd > tkStart && tkEnd - tkStart >= 84) {
                uint8_t tk[104] = {};
                DWORD tkLen = static_cast<DWORD>(std::min<uint64_t>(tkEnd - tkStart, sizeof(tk)));
                if (FileReadAt(hFile, tkStart, tk, tkLen)) {
                    uint8_t ver = tk[0];
                    size_t matOff = (ver == 1) ? 52 : 40;
                    size_t whOff = (ver == 1) ? 88 : 76;
                    if (tkLen >= whOff + 8) {
                        uint32_t trackW = ReadBE32(tk + whOff);
                        uint32_t trackH = ReadBE32(tk + whOff + 4);
                        if (trackW > 0 && trackH > 0) {
                            int32_t a = static_cast<int32_t>(ReadBE32(tk + matOff + 0));
                            int32_t b = static_cast<int32_t>(ReadBE32(tk + matOff + 4));
                            int32_t c = static_cast<int32_t>(ReadBE32(tk + matOff + 12));
                            int32_t d = static_cast<int32_t>(ReadBE32(tk + matOff + 16));
                            if (a == 0 && d == 0) {
                                if (b < 0 && c > 0) return WICBitmapTransformRotate270;
                                if (b > 0 && c < 0) return WICBitmapTransformRotate90;
                            } else if (a < 0 && d < 0 && b == 0 && c == 0) {
                                return WICBitmapTransformRotate180;
                            }
                            return WICBitmapTransformRotate0;
                        }
                    }
                }
            }
        }
        pos += sz;
    }
    return WICBitmapTransformRotate0;
}

bool TryExtractJpegFromRange(HANDLE hFile, uint64_t rangeStart, uint64_t rangeEnd,
                             std::vector<uint8_t>& outImgBytes) {
    if (rangeEnd <= rangeStart + 64) return false;
    const uint64_t maxAvail = std::min<uint64_t>(rangeEnd - rangeStart, 1536 * 1024);
    const DWORD firstRead = static_cast<DWORD>(std::min<uint64_t>(maxAvail, 512 * 1024));
    std::vector<uint8_t> buf(firstRead);
    DWORD got = 0;
    if (!FileReadAt(hFile, rangeStart, buf.data(), firstRead, &got) || got <= 64) {
        return false;
    }

    int soi = -1;
    const size_t soiLimit = std::min<size_t>(got - 3, 4096);
    for (size_t i = 0; i < soiLimit; ++i) {
        if (buf[i] == 0xFF && buf[i + 1] == 0xD8 && buf[i + 2] == 0xFF) {
            soi = static_cast<int>(i);
            break;
        }
    }
    if (soi < 0) return false;

    auto findEoi = [&](size_t startFrom) -> int {
        for (size_t j = startFrom; j + 1 < buf.size(); ++j) {
            if (buf[j] == 0xFF && buf[j + 1] == 0xD9) {
                return static_cast<int>(j + 2);
            }
        }
        return -1;
    };

    int eoi = findEoi(static_cast<size_t>(soi) + 4);
    if (eoi < 0 && maxAvail > firstRead) {
        const DWORD fullRead = static_cast<DWORD>(maxAvail);
        buf.resize(fullRead);
        if (FileReadAt(hFile, rangeStart + firstRead, buf.data() + firstRead, fullRead - firstRead, &got)) {
            eoi = findEoi(firstRead > 2 ? firstRead - 2 : static_cast<size_t>(soi) + 4);
        }
    }
    if (eoi > soi + 64) {
        outImgBytes.assign(buf.begin() + soi, buf.begin() + eoi);
        return true;
    }
    return false;
}

bool TryExtractEmbeddedMp4Image(const std::wstring& filePath,
                                std::vector<uint8_t>& outImgBytes,
                                WICBitmapTransformOptions& outRotation) {
    outImgBytes.clear();
    outRotation = WICBitmapTransformRotate0;

    HANDLE hFile = CreateFileW(filePath.c_str(), GENERIC_READ,
                               FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                               nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (hFile == INVALID_HANDLE_VALUE) return false;

    LARGE_INTEGER fileSizeLi{};
    if (!GetFileSizeEx(hFile, &fileSizeLi) || fileSizeLi.QuadPart < 32) {
        CloseHandle(hFile);
        return false;
    }
    const uint64_t fileSize = static_cast<uint64_t>(fileSizeLi.QuadPart);

    uint8_t probe[12] = {};
    if (!FileReadAt(hFile, 0, probe, 8)) {
        CloseHandle(hFile);
        return false;
    }
    const bool looksIsoBmff =
        std::memcmp(probe + 4, "ftyp", 4) == 0 ||
        std::memcmp(probe + 4, "moov", 4) == 0 ||
        std::memcmp(probe + 4, "wide", 4) == 0 ||
        std::memcmp(probe + 4, "mdat", 4) == 0 ||
        std::memcmp(probe + 4, "free", 4) == 0;
    if (!looksIsoBmff) {
        CloseHandle(hFile);
        return false;
    }

    uint64_t moovStart = 0, moovEnd = 0;
    if (!FindAtom(hFile, 0, fileSize, "moov", moovStart, moovEnd)) {
        CloseHandle(hFile);
        return false;
    }

    uint64_t udtaStart = 0, udtaEnd = 0;
    if (!FindAtom(hFile, moovStart, moovEnd, "udta", udtaStart, udtaEnd)) {
        CloseHandle(hFile);
        return false;
    }

    // Path A: Panasonic Lumix (moov -> udta -> PANA)
    uint64_t atomStart = 0, atomEnd = 0;
    if (FindAtom(hFile, udtaStart, udtaEnd, "PANA", atomStart, atomEnd) &&
        TryExtractJpegFromRange(hFile, atomStart, atomEnd, outImgBytes)) {
        outRotation = ReadVideoRotationFromMoov(hFile, moovStart, moovEnd);
        CloseHandle(hFile);
        return true;
    }

    // Path B: Camera embedded thumbnail atoms (moov -> udta -> THM / thmb)
    const char* thumbAtoms[] = { "THM ", "thmb" };
    for (const char* tag : thumbAtoms) {
        if (FindAtom(hFile, udtaStart, udtaEnd, tag, atomStart, atomEnd) &&
            TryExtractJpegFromRange(hFile, atomStart, atomEnd, outImgBytes)) {
            outRotation = ReadVideoRotationFromMoov(hFile, moovStart, moovEnd);
            CloseHandle(hFile);
            return true;
        }
    }

    // Path C: Standard MP4/M4V/MOV cover art (moov -> udta -> meta -> ilst -> covr -> data)
    uint64_t metaStart = 0, metaEnd = 0;
    if (FindAtom(hFile, udtaStart, udtaEnd, "meta", metaStart, metaEnd) && metaEnd > metaStart + 16) {
        uint64_t ilstStart = 0, ilstEnd = 0;
        bool hasIlst = FindAtom(hFile, metaStart + 4, metaEnd, "ilst", ilstStart, ilstEnd);
        if (!hasIlst) {
            hasIlst = FindAtom(hFile, metaStart, metaEnd, "ilst", ilstStart, ilstEnd);
        }
        if (hasIlst) {
            uint64_t covrStart = 0, covrEnd = 0;
            if (FindAtom(hFile, ilstStart, ilstEnd, "covr", covrStart, covrEnd)) {
                uint64_t dataStart = 0, dataEnd = 0;
                if (FindAtom(hFile, covrStart, covrEnd, "data", dataStart, dataEnd) &&
                    dataEnd > dataStart + 16 && (dataEnd - dataStart) <= 8 * 1024 * 1024) {
                    const uint64_t imgLen = (dataEnd - dataStart) - 8;
                    outImgBytes.resize(static_cast<size_t>(imgLen));
                    if (FileReadAt(hFile, dataStart + 8, outImgBytes.data(), static_cast<DWORD>(imgLen))) {
                        outRotation = WICBitmapTransformRotate0;
                        CloseHandle(hFile);
                        return true;
                    }
                    outImgBytes.clear();
                }
            }
        }
    }

    CloseHandle(hFile);
    return false;
}

HBITMAP DecodeImageBufferWithWIC(const std::vector<uint8_t>& imgBytes,
                                 UINT maxDim,
                                 WICBitmapTransformOptions rotation) {
    if (imgBytes.empty()) return nullptr;

    ComPtr<IWICImagingFactory> factory;
    HRESULT hr = CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER,
                                  IID_PPV_ARGS(&factory));
    if (FAILED(hr) || !factory) return nullptr;

    ComPtr<IWICStream> stream;
    hr = factory->CreateStream(&stream);
    if (FAILED(hr) || !stream) return nullptr;

    hr = stream->InitializeFromMemory(const_cast<BYTE*>(imgBytes.data()),
                                      static_cast<DWORD>(imgBytes.size()));
    if (FAILED(hr)) return nullptr;

    ComPtr<IWICBitmapDecoder> decoder;
    hr = factory->CreateDecoderFromStream(stream.ptr, nullptr, WICDecodeMetadataCacheOnDemand, &decoder);
    if (FAILED(hr) || !decoder) return nullptr;

    ComPtr<IWICBitmapFrameDecode> frame;
    hr = decoder->GetFrame(0, &frame);
    if (FAILED(hr) || !frame) return nullptr;

    UINT srcW = 0, srcH = 0;
    hr = frame->GetSize(&srcW, &srcH);
    if (FAILED(hr) || srcW == 0 || srcH == 0 || srcW > 16384 || srcH > 16384) return nullptr;

    UINT dim = std::max<UINT>(32, std::min<UINT>(maxDim, 2048));
    UINT dstW = srcW;
    UINT dstH = srcH;
    if (srcW > dim || srcH > dim) {
        double scale = std::min(static_cast<double>(dim) / srcW, static_cast<double>(dim) / srcH);
        dstW = std::max<UINT>(1, static_cast<UINT>(srcW * scale + 0.5));
        dstH = std::max<UINT>(1, static_cast<UINT>(srcH * scale + 0.5));
    }

    IWICBitmapSource* currentSource = frame.ptr;
    ComPtr<IWICBitmapScaler> scaler;
    if (dstW != srcW || dstH != srcH) {
        hr = factory->CreateBitmapScaler(&scaler);
        if (FAILED(hr) || !scaler) return nullptr;
        hr = scaler->Initialize(currentSource, dstW, dstH, WICBitmapInterpolationModeLinear);
        if (FAILED(hr)) return nullptr;
        currentSource = scaler.ptr;
    }

    ComPtr<IWICFormatConverter> converter;
    hr = factory->CreateFormatConverter(&converter);
    if (FAILED(hr) || !converter) return nullptr;

    hr = converter->Initialize(currentSource, GUID_WICPixelFormat32bppBGRA,
                               WICBitmapDitherTypeNone, nullptr, 0.0,
                               WICBitmapPaletteTypeCustom);
    if (FAILED(hr)) return nullptr;

    const UINT srcStride = dstW * 4;
    const UINT srcBufSize = srcStride * dstH;
    std::vector<uint8_t> pixels(srcBufSize);
    hr = converter->CopyPixels(nullptr, srcStride, srcBufSize, pixels.data());
    if (FAILED(hr)) return nullptr;

    const bool swapWH = (rotation == WICBitmapTransformRotate90 || rotation == WICBitmapTransformRotate270);
    const UINT finalW = swapWH ? dstH : dstW;
    const UINT finalH = swapWH ? dstW : dstH;

    BITMAPINFO bmi{};
    bmi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    bmi.bmiHeader.biWidth = static_cast<LONG>(finalW);
    bmi.bmiHeader.biHeight = -static_cast<LONG>(finalH);
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    void* bits = nullptr;
    HBITMAP hBmp = CreateDIBSection(nullptr, &bmi, DIB_RGB_COLORS, &bits, nullptr, 0);
    if (!hBmp || !bits) {
        if (hBmp) DeleteObject(hBmp);
        return nullptr;
    }

    const uint32_t* srcPx = reinterpret_cast<const uint32_t*>(pixels.data());
    uint32_t* dstPx = static_cast<uint32_t*>(bits);

    for (UINT y = 0; y < dstH; ++y) {
        for (UINT x = 0; x < dstW; ++x) {
            uint32_t px = srcPx[y * dstW + x] | 0xFF000000u;
            UINT dx = x, dy = y;
            if (rotation == WICBitmapTransformRotate90) {
                dx = dstH - 1 - y;
                dy = x;
            } else if (rotation == WICBitmapTransformRotate180) {
                dx = dstW - 1 - x;
                dy = dstH - 1 - y;
            } else if (rotation == WICBitmapTransformRotate270) {
                dx = y;
                dy = dstW - 1 - x;
            }
            dstPx[dy * finalW + dx] = px;
        }
    }

    return hBmp;
}

bool TryNativeWindowsThumb(const std::wstring& filePath, UINT cx, HBITMAP* phbmp, WTS_ALPHATYPE* pdwAlpha) {
    ComPtr<IThumbnailProvider> nativeProv;
    HRESULT hr = CoCreateInstance(CLSID_WindowsVideoThumb, nullptr, CLSCTX_INPROC_SERVER,
                                  IID_PPV_ARGS(&nativeProv));
    if (FAILED(hr) || !nativeProv) return false;

    bool initialized = false;
    ComPtr<IInitializeWithStream> initStream;
    if (SUCCEEDED(nativeProv->QueryInterface(IID_PPV_ARGS(&initStream))) && initStream) {
        ComPtr<IStream> fileStream;
        if (SUCCEEDED(SHCreateStreamOnFileEx(filePath.c_str(),
                                             STGM_READ | STGM_SHARE_DENY_NONE,
                                             FILE_ATTRIBUTE_NORMAL, FALSE, nullptr, &fileStream)) &&
            fileStream) {
            if (SUCCEEDED(initStream->Initialize(fileStream.ptr, STGM_READ))) {
                initialized = true;
            }
        }
    }

    if (!initialized) {
        ComPtr<IInitializeWithFile> initFile;
        if (SUCCEEDED(nativeProv->QueryInterface(IID_PPV_ARGS(&initFile))) && initFile) {
            if (SUCCEEDED(initFile->Initialize(filePath.c_str(), STGM_READ))) {
                initialized = true;
            }
        }
    }

    if (!initialized) return false;

    HBITMAP hBmp = nullptr;
    WTS_ALPHATYPE alpha = WTSAT_UNKNOWN;
    hr = nativeProv->GetThumbnail(cx, &hBmp, &alpha);
    if (SUCCEEDED(hr) && hBmp != nullptr) {
        *phbmp = hBmp;
        *pdwAlpha = (alpha == WTSAT_UNKNOWN) ? WTSAT_RGB : alpha;
        return true;
    }
    return false;
}

std::wstring QuoteArg(const std::wstring& arg) {
    std::wstring out = L"\"";
    size_t backslashes = 0;
    for (wchar_t c : arg) {
        if (c == L'\\') {
            ++backslashes;
        } else if (c == L'"') {
            out.append(backslashes * 2 + 1, L'\\');
            out.push_back(L'"');
            backslashes = 0;
        } else {
            if (backslashes > 0) {
                out.append(backslashes, L'\\');
                backslashes = 0;
            }
            out.push_back(c);
        }
    }
    if (backslashes > 0) out.append(backslashes * 2, L'\\');
    out.push_back(L'"');
    return out;
}

bool RunFFmpegCaptureBmp(const std::wstring& ffmpegPath,
                         const std::wstring& videoPath,
                         UINT maxDim,
                         uint32_t seekSeconds,
                         bool fastKeyframeSeek,
                         std::vector<uint8_t>& outBmp) {
    outBmp.clear();
    UINT dim = std::max<UINT>(32, std::min<UINT>(maxDim, 2048));

    std::wstring cmd = QuoteArg(ffmpegPath);
    cmd += L" -hide_banner -loglevel error -nostdin -probesize 65536 -analyzeduration 0 -threads 4 -skip_loop_filter all -flags2 fast";
    if (fastKeyframeSeek && seekSeconds > 0) {
        cmd += L" -noaccurate_seek -ss ";
        cmd += std::to_wstring(seekSeconds);
        cmd += L" -skip_frame nokey";
    } else {
        cmd += L" -ss 0";
    }
    cmd += L" -i ";
    cmd += QuoteArg(videoPath);
    cmd += L" -map 0:v:0 -an -sn -dn -frames:v 1 -vf ";
    cmd += L"\"scale='min(";
    cmd += std::to_wstring(dim);
    cmd += L",iw)':'min(";
    cmd += std::to_wstring(dim);
    cmd += L",ih)':force_original_aspect_ratio=decrease:flags=fast_bilinear\"";
    cmd += L" -pix_fmt bgra -f image2pipe -vcodec bmp pipe:1";

    SECURITY_ATTRIBUTES sa{};
    sa.nLength = sizeof(sa);
    sa.bInheritHandle = TRUE;

    HANDLE hStdoutRead = nullptr;
    HANDLE hStdoutWrite = nullptr;
    if (!CreatePipe(&hStdoutRead, &hStdoutWrite, &sa, 262144)) return false;
    SetHandleInformation(hStdoutRead, HANDLE_FLAG_INHERIT, 0);

    HANDLE hNul = CreateFileW(L"NUL", GENERIC_READ | GENERIC_WRITE,
                              FILE_SHARE_READ | FILE_SHARE_WRITE, &sa,
                              OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr);

    STARTUPINFOW si{};
    si.cb = sizeof(si);
    si.dwFlags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
    si.wShowWindow = SW_HIDE;
    si.hStdInput = (hNul != INVALID_HANDLE_VALUE) ? hNul : nullptr;
    si.hStdError = (hNul != INVALID_HANDLE_VALUE) ? hNul : nullptr;
    si.hStdOutput = hStdoutWrite;

    PROCESS_INFORMATION pi{};
    std::vector<wchar_t> cmdBuf(cmd.begin(), cmd.end());
    cmdBuf.push_back(L'\0');

    BOOL created = CreateProcessW(
        ffmpegPath.c_str(), cmdBuf.data(), nullptr, nullptr, TRUE,
        CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS, nullptr, nullptr, &si, &pi);

    CloseHandle(hStdoutWrite);
    if (hNul != INVALID_HANDLE_VALUE) CloseHandle(hNul);

    if (!created) {
        CloseHandle(hStdoutRead);
        return false;
    }

    constexpr size_t kMaxBmpBytes = 20 * 1024 * 1024;
    constexpr DWORD kTimeoutMs = 10000;
    const ULONGLONG startTick = GetTickCount64();

    uint8_t chunk[32768];
    bool timedOut = false;

    for (;;) {
        DWORD avail = 0;
        if (PeekNamedPipe(hStdoutRead, nullptr, 0, nullptr, &avail, nullptr) && avail > 0) {
            DWORD toRead = std::min<DWORD>(avail, static_cast<DWORD>(sizeof(chunk)));
            DWORD got = 0;
            if (ReadFile(hStdoutRead, chunk, toRead, &got, nullptr) && got > 0) {
                if (outBmp.size() + got > kMaxBmpBytes) {
                    TerminateProcess(pi.hProcess, 1);
                    outBmp.clear();
                    break;
                }
                outBmp.insert(outBmp.end(), chunk, chunk + got);
            }
            continue;
        }

        if (WaitForSingleObject(pi.hProcess, 15) == WAIT_OBJECT_0) {
            for (;;) {
                DWORD remAvail = 0;
                if (!PeekNamedPipe(hStdoutRead, nullptr, 0, nullptr, &remAvail, nullptr) || remAvail == 0) break;
                DWORD toRead = std::min<DWORD>(remAvail, static_cast<DWORD>(sizeof(chunk)));
                DWORD got = 0;
                if (!ReadFile(hStdoutRead, chunk, toRead, &got, nullptr) || got == 0) break;
                if (outBmp.size() + got > kMaxBmpBytes) {
                    outBmp.clear();
                    break;
                }
                outBmp.insert(outBmp.end(), chunk, chunk + got);
            }
            break;
        }

        if (GetTickCount64() - startTick > kTimeoutMs) {
            timedOut = true;
            TerminateProcess(pi.hProcess, 1);
            WaitForSingleObject(pi.hProcess, 1000);
            outBmp.clear();
            break;
        }
    }

    DWORD exitCode = 1;
    GetExitCodeProcess(pi.hProcess, &exitCode);

    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    CloseHandle(hStdoutRead);

    return !timedOut && exitCode == 0 && outBmp.size() >= (sizeof(BITMAPFILEHEADER) + sizeof(BITMAPINFOHEADER));
}

HBITMAP CreateHBitmapFromBmpBytes(const std::vector<uint8_t>& bmp) {
    if (bmp.size() < sizeof(BITMAPFILEHEADER) + sizeof(BITMAPINFOHEADER)) return nullptr;

    BITMAPFILEHEADER bfh{};
    std::memcpy(&bfh, bmp.data(), sizeof(bfh));
    if (bfh.bfType != 0x4D42) return nullptr;

    BITMAPINFOHEADER bih{};
    std::memcpy(&bih, bmp.data() + sizeof(BITMAPFILEHEADER), sizeof(bih));

    const int width = bih.biWidth;
    const bool srcTopDown = (bih.biHeight < 0);
    const int height = srcTopDown ? -bih.biHeight : bih.biHeight;

    if (width <= 0 || height <= 0 || width > 4096 || height > 4096) return nullptr;
    if (bih.biBitCount != 32 && bih.biBitCount != 24) return nullptr;
    if (bih.biCompression != BI_RGB && bih.biCompression != BI_BITFIELDS) return nullptr;

    const size_t srcStride = ((static_cast<size_t>(width) * bih.biBitCount + 31) / 32) * 4;
    const size_t pixelOffset = bfh.bfOffBits;
    if (pixelOffset > bmp.size() || srcStride * static_cast<size_t>(height) > bmp.size() - pixelOffset) {
        return nullptr;
    }

    BITMAPINFO dstInfo{};
    dstInfo.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    dstInfo.bmiHeader.biWidth = width;
    dstInfo.bmiHeader.biHeight = -height;
    dstInfo.bmiHeader.biPlanes = 1;
    dstInfo.bmiHeader.biBitCount = 32;
    dstInfo.bmiHeader.biCompression = BI_RGB;

    void* dstBits = nullptr;
    HBITMAP hBmp = CreateDIBSection(nullptr, &dstInfo, DIB_RGB_COLORS, &dstBits, nullptr, 0);
    if (!hBmp || !dstBits) {
        if (hBmp) DeleteObject(hBmp);
        return nullptr;
    }

    const uint8_t* srcBase = bmp.data() + pixelOffset;
    uint8_t* dstBase = static_cast<uint8_t*>(dstBits);
    const size_t dstStride = static_cast<size_t>(width) * 4;

    for (int y = 0; y < height; ++y) {
        const int srcY = srcTopDown ? y : (height - 1 - y);
        const uint8_t* srcRow = srcBase + static_cast<size_t>(srcY) * srcStride;
        uint8_t* dstRow = dstBase + static_cast<size_t>(y) * dstStride;

        if (bih.biBitCount == 32) {
            for (int x = 0; x < width; ++x) {
                dstRow[x * 4 + 0] = srcRow[x * 4 + 0];
                dstRow[x * 4 + 1] = srcRow[x * 4 + 1];
                dstRow[x * 4 + 2] = srcRow[x * 4 + 2];
                dstRow[x * 4 + 3] = 0xFF;
            }
        } else {
            for (int x = 0; x < width; ++x) {
                dstRow[x * 4 + 0] = srcRow[x * 3 + 0];
                dstRow[x * 4 + 1] = srcRow[x * 3 + 1];
                dstRow[x * 4 + 2] = srcRow[x * 3 + 2];
                dstRow[x * 4 + 3] = 0xFF;
            }
        }
    }

    return hBmp;
}

HRESULT ExtractThumbnailInternal(const std::wstring& filePath,
                                 UINT cx,
                                 HBITMAP* phbmp,
                                 WTS_ALPHATYPE* pdwAlpha,
                                 int* outTierUsed) {
    *phbmp = nullptr;
    *pdwAlpha = WTSAT_UNKNOWN;
    if (outTierUsed) *outTierUsed = 0;

    if (filePath.empty() || !FileExists(filePath)) {
        return E_FAIL;
    }

    const ProviderConfig cfg = LoadConfig();

    // Tier 1: Instant embedded JPEG/PNG via WIC (~4-15 ms)
    if (cfg.enableTier1) {
        std::vector<uint8_t> embeddedImg;
        WICBitmapTransformOptions rotation = WICBitmapTransformRotate0;
        if (TryExtractEmbeddedMp4Image(filePath, embeddedImg, rotation)) {
            HBITMAP hBmp = DecodeImageBufferWithWIC(embeddedImg, cx, rotation);
            if (hBmp) {
                *phbmp = hBmp;
                *pdwAlpha = WTSAT_RGB;
                if (outTierUsed) *outTierUsed = 1;
                return S_OK;
            }
        }
    }

    // Tier 2: Native Windows Media Foundation hardware-accelerated handler (~15-40 ms)
    if (cfg.enableTier2) {
        if (TryNativeWindowsThumb(filePath, cx, phbmp, pdwAlpha)) {
            if (outTierUsed) *outTierUsed = 2;
            return S_OK;
        }
    }

    // Tier 3: Universal ARM64 FFmpeg fallback
    if (cfg.enableTier3) {
        const std::wstring ffmpegPath = ResolveFFmpegPath(cfg.ffmpegPath);
        if (!ffmpegPath.empty()) {
            std::vector<uint8_t> bmp;
            bool ok = false;
            if (cfg.seekSeconds > 0) {
                ok = RunFFmpegCaptureBmp(ffmpegPath, filePath, cx, cfg.seekSeconds, true, bmp);
            }
            if (!ok) {
                ok = RunFFmpegCaptureBmp(ffmpegPath, filePath, cx, 0, false, bmp);
            }
            if (ok) {
                HBITMAP hBmp = CreateHBitmapFromBmpBytes(bmp);
                if (hBmp) {
                    *phbmp = hBmp;
                    *pdwAlpha = WTSAT_RGB;
                    if (outTierUsed) *outTierUsed = 3;
                    return S_OK;
                }
            }
        }
    }

    return WTS_E_FAILEDEXTRACTION;
}

} // namespace

class CThumbARMProvider final : public IInitializeWithItem,
                                public IInitializeWithFile,
                                public IThumbnailProvider {
public:
    CThumbARMProvider() { g_cDllRef.fetch_add(1, std::memory_order_relaxed); }
    ~CThumbARMProvider() { g_cDllRef.fetch_sub(1, std::memory_order_relaxed); }

    IFACEMETHODIMP QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        *ppv = nullptr;
        if (IsEqualIID(riid, IID_IUnknown) || IsEqualIID(riid, IID_IThumbnailProvider)) {
            *ppv = static_cast<IThumbnailProvider*>(this);
        } else if (IsEqualIID(riid, IID_IInitializeWithItem)) {
            *ppv = static_cast<IInitializeWithItem*>(this);
        } else if (IsEqualIID(riid, IID_IInitializeWithFile)) {
            *ppv = static_cast<IInitializeWithFile*>(this);
        } else {
            return E_NOINTERFACE;
        }
        AddRef();
        return S_OK;
    }

    IFACEMETHODIMP_(ULONG) AddRef() override {
        return static_cast<ULONG>(m_cRef.fetch_add(1, std::memory_order_relaxed) + 1);
    }

    IFACEMETHODIMP_(ULONG) Release() override {
        long c = m_cRef.fetch_sub(1, std::memory_order_acq_rel) - 1;
        if (c == 0) delete this;
        return static_cast<ULONG>(c);
    }

    IFACEMETHODIMP Initialize(IShellItem* psi, DWORD /*grfMode*/) override {
        if (!psi) return E_INVALIDARG;
        if (!m_filePath.empty()) return HRESULT_FROM_WIN32(ERROR_ALREADY_INITIALIZED);

        PWSTR pszPath = nullptr;
        HRESULT hr = psi->GetDisplayName(SIGDN_FILESYSPATH, &pszPath);
        if (FAILED(hr) || !pszPath) return E_FAIL;
        m_filePath.assign(pszPath);
        CoTaskMemFree(pszPath);
        return S_OK;
    }

    IFACEMETHODIMP Initialize(LPCWSTR pszFilePath, DWORD /*grfMode*/) override {
        if (!pszFilePath || !pszFilePath[0]) return E_INVALIDARG;
        if (!m_filePath.empty()) return HRESULT_FROM_WIN32(ERROR_ALREADY_INITIALIZED);
        m_filePath.assign(pszFilePath);
        return S_OK;
    }

    IFACEMETHODIMP GetThumbnail(UINT cx, HBITMAP* phbmp, WTS_ALPHATYPE* pdwAlpha) override {
        if (!phbmp || !pdwAlpha) return E_POINTER;
        return ExtractThumbnailInternal(m_filePath, cx, phbmp, pdwAlpha, nullptr);
    }

private:
    std::atomic<long> m_cRef{ 1 };
    std::wstring m_filePath;
};

class CClassFactory final : public IClassFactory {
public:
    CClassFactory() { g_cDllRef.fetch_add(1, std::memory_order_relaxed); }
    ~CClassFactory() { g_cDllRef.fetch_sub(1, std::memory_order_relaxed); }

    IFACEMETHODIMP QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        *ppv = nullptr;
        if (IsEqualIID(riid, IID_IUnknown) || IsEqualIID(riid, IID_IClassFactory)) {
            *ppv = static_cast<IClassFactory*>(this);
            AddRef();
            return S_OK;
        }
        return E_NOINTERFACE;
    }

    IFACEMETHODIMP_(ULONG) AddRef() override {
        return static_cast<ULONG>(m_cRef.fetch_add(1, std::memory_order_relaxed) + 1);
    }

    IFACEMETHODIMP_(ULONG) Release() override {
        long c = m_cRef.fetch_sub(1, std::memory_order_acq_rel) - 1;
        if (c == 0) delete this;
        return static_cast<ULONG>(c);
    }

    IFACEMETHODIMP CreateInstance(IUnknown* pUnkOuter, REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        *ppv = nullptr;
        if (pUnkOuter != nullptr) return CLASS_E_NOAGGREGATION;

        CThumbARMProvider* pObj = new (std::nothrow) CThumbARMProvider();
        if (!pObj) return E_OUTOFMEMORY;

        HRESULT hr = pObj->QueryInterface(riid, ppv);
        pObj->Release();
        return hr;
    }

    IFACEMETHODIMP LockServer(BOOL fLock) override {
        if (fLock) g_cDllRef.fetch_add(1, std::memory_order_relaxed);
        else g_cDllRef.fetch_sub(1, std::memory_order_relaxed);
        return S_OK;
    }

private:
    std::atomic<long> m_cRef{ 1 };
};

BOOL APIENTRY DllMain(HINSTANCE hinstDLL, DWORD fdwReason, LPVOID /*lpvReserved*/) {
    if (fdwReason == DLL_PROCESS_ATTACH) {
        g_hInst = hinstDLL;
        DisableThreadLibraryCalls(hinstDLL);
    }
    return TRUE;
}

STDAPI DllCanUnloadNow() {
    return (g_cDllRef.load(std::memory_order_acquire) == 0) ? S_OK : S_FALSE;
}

STDAPI DllGetClassObject(REFCLSID rclsid, REFIID riid, void** ppv) {
    if (!ppv) return E_POINTER;
    *ppv = nullptr;
    if (!IsEqualCLSID(rclsid, CLSID_ThumbARMProvider)) {
        return CLASS_E_CLASSNOTAVAILABLE;
    }

    CClassFactory* pFactory = new (std::nothrow) CClassFactory();
    if (!pFactory) return E_OUTOFMEMORY;

    HRESULT hr = pFactory->QueryInterface(riid, ppv);
    pFactory->Release();
    return hr;
}

// Diagnostic C API used by ThumbARM.exe Live Test & Benchmark tab
// Returns 0 on success (writes RGBA8 top-down buffer allocated with HeapAlloc), non-zero on failure.
extern "C" __declspec(dllexport) int __stdcall ThumbARM_TestExtract(
    const wchar_t* filePath,
    uint32_t maxDim,
    uint32_t* outWidth,
    uint32_t* outHeight,
    int* outTierUsed,
    uint8_t** outRgbaPixels) {

    if (!filePath || !outWidth || !outHeight || !outTierUsed || !outRgbaPixels) return -1;
    *outWidth = 0;
    *outHeight = 0;
    *outTierUsed = 0;
    *outRgbaPixels = nullptr;

    HRESULT hrCo = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);
    bool shouldUninit = SUCCEEDED(hrCo);

    HBITMAP hBmp = nullptr;
    WTS_ALPHATYPE alpha = WTSAT_UNKNOWN;
    int tier = 0;
    HRESULT hr = ExtractThumbnailInternal(filePath, maxDim, &hBmp, &alpha, &tier);
    if (FAILED(hr) || !hBmp) {
        if (shouldUninit) CoUninitialize();
        return static_cast<int>(hr);
    }

    BITMAP bm{};
    if (GetObjectW(hBmp, sizeof(bm), &bm) == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0) {
        DeleteObject(hBmp);
        if (shouldUninit) CoUninitialize();
        return -2;
    }

    const uint32_t w = static_cast<uint32_t>(bm.bmWidth);
    const uint32_t h = static_cast<uint32_t>(bm.bmHeight);
    const size_t byteCount = static_cast<size_t>(w) * static_cast<size_t>(h) * 4;

    uint8_t* rgba = static_cast<uint8_t*>(HeapAlloc(GetProcessHeap(), 0, byteCount));
    if (!rgba) {
        DeleteObject(hBmp);
        if (shouldUninit) CoUninitialize();
        return -3;
    }

    BITMAPINFO bmi{};
    bmi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    bmi.bmiHeader.biWidth = static_cast<LONG>(w);
    bmi.bmiHeader.biHeight = -static_cast<LONG>(h); // Top-down
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    HDC hdc = GetDC(nullptr);
    int lines = GetDIBits(hdc, hBmp, 0, h, rgba, &bmi, DIB_RGB_COLORS);
    ReleaseDC(nullptr, hdc);
    DeleteObject(hBmp);
    if (shouldUninit) CoUninitialize();

    if (lines == 0) {
        HeapFree(GetProcessHeap(), 0, rgba);
        return -4;
    }

    // Convert BGRA -> RGBA and force opaque alpha
    for (size_t i = 0; i < byteCount; i += 4) {
        std::swap(rgba[i + 0], rgba[i + 2]);
        rgba[i + 3] = 0xFF;
    }

    *outWidth = w;
    *outHeight = h;
    *outTierUsed = tier;
    *outRgbaPixels = rgba;
    return 0;
}

extern "C" __declspec(dllexport) void __stdcall ThumbARM_FreeBuffer(uint8_t* ptr) {
    if (ptr) {
        HeapFree(GetProcessHeap(), 0, ptr);
    }
}
