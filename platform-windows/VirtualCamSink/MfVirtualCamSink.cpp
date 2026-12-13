// App side of the TruongStream Virtual Camera on Windows 11.
//
// - Installs the media source DLL (VirtualCamSource/) to Program Files and registers its COM
//   class under HKLM. That's the one step that needs an admin prompt.
// - Creates the camera with Windows' own MFCreateVirtualCamera (no driver), for as long as
//   the app runs.
// - Serves the newest graded frame to the media source over a local named pipe.
#ifdef _WIN32
#include <windows.h>
#include <objbase.h>
#include <mfapi.h>
#include <mfidl.h>
#include <sddl.h>
#include <shellapi.h>
#include <shlobj.h>
#include <wrl/client.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <future>
#include <memory>
#include <mutex>
#include <new>
#include <string>
#include <thread>
#include <vector>

#if __has_include(<mfvirtualcamera.h>)
#include <mfvirtualcamera.h>
#define TS_HAS_MF_VCAM_HEADER 1
#else
#define TS_HAS_MF_VCAM_HEADER 0
#endif

#include "../VirtualCamSource/TsVcamProtocol.h"

namespace truongstream {

using Microsoft::WRL::ComPtr;

namespace {

constexpr wchar_t kClsidKey[] = L"SOFTWARE\\Classes\\CLSID\\{8A2D5140-4A1E-4A92-9A54-7D83B8E01001}";
constexpr wchar_t kInprocKey[] = L"SOFTWARE\\Classes\\CLSID\\{8A2D5140-4A1E-4A92-9A54-7D83B8E01001}\\InprocServer32";
constexpr DWORD kMaxPipeInstances = 8;
constexpr ULONGLONG kConsumerWindowMs = 2000;

bool WindowsBuildAtLeast(DWORD build) {
    using FnRtlGetVersion = LONG(WINAPI*)(OSVERSIONINFOW*);
    HMODULE ntdll = GetModuleHandleW(L"ntdll.dll");
    if (!ntdll) return false;
    auto fn = reinterpret_cast<FnRtlGetVersion>(GetProcAddress(ntdll, "RtlGetVersion"));
    if (!fn) return false;
    OSVERSIONINFOW info{};
    info.dwOSVersionInfoSize = sizeof(info);
    if (fn(&info) != 0) return false;
    if (info.dwMajorVersion != 10) return info.dwMajorVersion > 10;
    return info.dwBuildNumber >= build;
}

void* FindCreateVirtualCamera() {
    HMODULE mod = LoadLibraryExW(L"mfsensorgroup.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!mod) return nullptr;
    return reinterpret_cast<void*>(GetProcAddress(mod, "MFCreateVirtualCamera"));
}

// %ProgramFiles%\TruongStream\VirtualCamera\truongstream_vcam_v<N>.dll. Program Files is
// only writable by admins, which matters because Windows loads this DLL into its camera
// services. The per-user app folder under AppData isn't readable by those services anyway.
std::wstring InstallDirectory() {
    PWSTR programFiles = nullptr;
    if (FAILED(SHGetKnownFolderPath(FOLDERID_ProgramFiles, 0, nullptr, &programFiles))) return {};
    std::wstring dir = std::wstring(programFiles) + L"\\TruongStream\\VirtualCamera";
    CoTaskMemFree(programFiles);
    return dir;
}

std::wstring InstalledFileName() {
    return L"truongstream_vcam_v" + std::to_wstring(tsvcam::kSourceVersion) + L".dll";
}

std::wstring InstallPath() {
    const std::wstring dir = InstallDirectory();
    return dir.empty() ? dir : dir + L"\\" + InstalledFileName();
}

bool FileExists(const std::wstring& path) {
    const DWORD attrs = GetFileAttributesW(path.c_str());
    return attrs != INVALID_FILE_ATTRIBUTES && !(attrs & FILE_ATTRIBUTE_DIRECTORY);
}

std::wstring RegisteredPath() {
    HKEY key = nullptr;
    if (RegOpenKeyExW(HKEY_LOCAL_MACHINE, kInprocKey, 0, KEY_READ | KEY_WOW64_64KEY, &key) != ERROR_SUCCESS) return {};
    wchar_t buffer[MAX_PATH * 2] = {};
    DWORD size = sizeof(buffer) - sizeof(wchar_t);
    DWORD type = 0;
    const LONG rc = RegQueryValueExW(key, nullptr, nullptr, &type, reinterpret_cast<BYTE*>(buffer), &size);
    RegCloseKey(key);
    if (rc != ERROR_SUCCESS || (type != REG_SZ && type != REG_EXPAND_SZ)) return {};
    return buffer;
}

LONG SetString(HKEY key, const wchar_t* name, const std::wstring& value) {
    return RegSetValueExW(key, name, 0, REG_SZ, reinterpret_cast<const BYTE*>(value.c_str()),
                          static_cast<DWORD>((value.size() + 1) * sizeof(wchar_t)));
}

HRESULT WriteFileAtomically(const std::wstring& path, const uint8_t* bytes, size_t length) {
    const std::wstring temp = path + L".tmp";
    HANDLE file = CreateFileW(temp.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (file == INVALID_HANDLE_VALUE) return HRESULT_FROM_WIN32(GetLastError());
    DWORD written = 0;
    const BOOL ok = WriteFile(file, bytes, static_cast<DWORD>(length), &written, nullptr) && written == length;
    const DWORD error = GetLastError();
    CloseHandle(file);
    if (!ok) {
        DeleteFileW(temp.c_str());
        return HRESULT_FROM_WIN32(error ? error : ERROR_WRITE_FAULT);
    }
    if (!MoveFileExW(temp.c_str(), path.c_str(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)) {
        const DWORD moveError = GetLastError();
        DeleteFileW(temp.c_str());
        return HRESULT_FROM_WIN32(moveError);
    }
    return S_OK;
}

// Older versions of the DLL are removed when they aren't in use; one that Windows still has
// loaded stays until a later install.
void RemoveOlderVersions(const std::wstring& dir) {
    WIN32_FIND_DATAW data{};
    HANDLE find = FindFirstFileW((dir + L"\\truongstream_vcam_v*.dll").c_str(), &data);
    if (find == INVALID_HANDLE_VALUE) return;
    const std::wstring current = InstalledFileName();
    do {
        if (_wcsicmp(data.cFileName, current.c_str()) != 0) {
            DeleteFileW((dir + L"\\" + data.cFileName).c_str());
        }
    } while (FindNextFileW(find, &data));
    FindClose(find);
}

// Letterboxes the newest frame into width x height NV12 (nearest neighbour). Borders are
// black so a 3:2 camera isn't stretched in a 16:9 call.
void ScaleNv12Fit(const std::vector<uint8_t>& src, uint32_t sw, uint32_t sh, uint32_t dw, uint32_t dh, std::vector<uint8_t>& dst) {
    dst.resize(tsvcam::Nv12Size(dw, dh));
    if (sw == dw && sh == dh) {
        std::memcpy(dst.data(), src.data(), dst.size());
        return;
    }
    uint8_t* dstY = dst.data();
    uint8_t* dstUv = dstY + static_cast<size_t>(dw) * dh;
    const uint8_t* srcY = src.data();
    const uint8_t* srcUv = srcY + static_cast<size_t>(sw) * sh;
    const uint32_t srcUvStride = (sw / 2) * 2;

    uint32_t fw = dw, fh = dh;
    if (static_cast<uint64_t>(sw) * dh > static_cast<uint64_t>(sh) * dw) {
        fh = static_cast<uint32_t>(static_cast<uint64_t>(dw) * sh / sw);
    } else {
        fw = static_cast<uint32_t>(static_cast<uint64_t>(dh) * sw / sh);
    }
    fw = std::min(dw, std::max<uint32_t>(2, fw & ~1u));
    fh = std::min(dh, std::max<uint32_t>(2, fh & ~1u));
    const uint32_t ox = ((dw - fw) / 2) & ~1u;
    const uint32_t oy = ((dh - fh) / 2) & ~1u;

    if (fw != dw || fh != dh) {
        std::memset(dstY, 16, static_cast<size_t>(dw) * dh);
        std::memset(dstUv, 128, static_cast<size_t>(dw / 2) * (dh / 2) * 2);
    }

    std::vector<uint32_t> xmap(fw);
    for (uint32_t x = 0; x < fw; ++x) xmap[x] = static_cast<uint32_t>(static_cast<uint64_t>(x) * sw / fw);
    for (uint32_t y = 0; y < fh; ++y) {
        const uint8_t* srow = srcY + static_cast<size_t>(static_cast<uint64_t>(y) * sh / fh) * sw;
        uint8_t* drow = dstY + static_cast<size_t>(oy + y) * dw + ox;
        for (uint32_t x = 0; x < fw; ++x) drow[x] = srow[xmap[x]];
    }

    const uint32_t cfw = fw / 2, cfh = fh / 2, csw = sw / 2, csh = sh / 2;
    if (csw == 0 || csh == 0) return;
    for (uint32_t x = 0; x < cfw; ++x) xmap[x] = static_cast<uint32_t>(static_cast<uint64_t>(x) * csw / cfw);
    for (uint32_t y = 0; y < cfh; ++y) {
        const uint8_t* srow = srcUv + static_cast<size_t>(static_cast<uint64_t>(y) * csh / cfh) * srcUvStride;
        uint8_t* drow = dstUv + static_cast<size_t>(oy / 2 + y) * dw + ox;
        for (uint32_t x = 0; x < cfw; ++x) {
            drow[2 * x] = srow[2 * xmap[x]];
            drow[2 * x + 1] = srow[2 * xmap[x] + 1];
        }
    }
}

struct Frame {
    std::vector<uint8_t> nv12;
    uint32_t width = 0;
    uint32_t height = 0;
    uint64_t sequence = 0;
};

// Local named pipe that hands the newest frame to each media source that asks. Only this
// user, admins, the system and the camera services can open it, and only from this machine.
class FramePipeServer {
public:
    FramePipeServer() : shared_(std::make_shared<Shared>()) {}
    ~FramePipeServer() { Stop(); }

    HRESULT Start() {
        if (accept_.joinable()) return S_OK;
        if (shared_->stop) {
            ResetEvent(shared_->stop);
        } else {
            shared_->stop = CreateEventW(nullptr, TRUE, FALSE, nullptr);
            if (!shared_->stop) return HRESULT_FROM_WIN32(GetLastError());
        }
        if (!BuildSecurity()) return HRESULT_FROM_WIN32(GetLastError());
        auto shared = shared_;
        accept_ = std::thread([shared] { AcceptLoop(shared); });
        return S_OK;
    }

    void Stop() {
        if (!accept_.joinable()) return;
        SetEvent(shared_->stop);
        accept_.join();
        // Client threads hold their own reference to the shared state and exit on the event.
    }

    void Push(const uint8_t* y, size_t yLen, const uint8_t* uv, size_t uvLen, uint32_t width, uint32_t height) {
        if (width < 2 || height < 2 || width > 8192 || height > 8192) return;
        const size_t ySize = static_cast<size_t>(width) * height;
        const size_t uvSize = static_cast<size_t>(width / 2) * (height / 2) * 2;
        if (yLen < ySize || uvLen < uvSize) return;
        auto frame = std::make_shared<Frame>();
        frame->nv12.resize(ySize + uvSize);
        std::memcpy(frame->nv12.data(), y, ySize);
        std::memcpy(frame->nv12.data() + ySize, uv, uvSize);
        frame->width = width;
        frame->height = height;
        {
            std::lock_guard<std::mutex> guard(shared_->frameLock);
            frame->sequence = ++shared_->sequence;
            shared_->frame = std::move(frame);
        }
        shared_->frameReady.notify_all();
    }

    void ClearFrame() {
        std::lock_guard<std::mutex> guard(shared_->frameLock);
        shared_->frame.reset();
    }

    // Highest frame rate a reading app chose (0 when none is reading), so the app hands over
    // frames only as often as they're shown.
    uint32_t WantedFps() const {
        const ULONGLONG now = GetTickCount64();
        uint32_t fps = 0;
        for (DWORD i = 0; i < kMaxPipeInstances; ++i) {
            const ULONGLONG last = shared_->lastRequest[i].load();
            if (last != 0 && now - last <= kConsumerWindowMs) fps = std::max(fps, shared_->requestedFps[i].load());
        }
        return fps;
    }

    // Media sources that asked for a frame in the last two seconds.
    uint32_t Consumers() const {
        const ULONGLONG now = GetTickCount64();
        uint32_t count = 0;
        for (const auto& slot : shared_->lastRequest) {
            const ULONGLONG last = slot.load();
            if (last != 0 && now - last <= kConsumerWindowMs) ++count;
        }
        return count;
    }

private:
    struct Shared {
        HANDLE stop = nullptr;
        std::wstring sddl;
        std::mutex frameLock;
        std::condition_variable frameReady;
        std::shared_ptr<const Frame> frame;
        uint64_t sequence = 0;
        std::atomic<ULONGLONG> lastRequest[kMaxPipeInstances];
        std::atomic<uint32_t> requestedFps[kMaxPipeInstances];
        std::atomic<bool> slotUsed[kMaxPipeInstances];
        Shared() {
            for (DWORD i = 0; i < kMaxPipeInstances; ++i) {
                lastRequest[i].store(0);
                requestedFps[i].store(0);
                slotUsed[i].store(false);
            }
        }
        ~Shared() {
            if (stop) CloseHandle(stop);
        }
    };

    bool BuildSecurity() {
        // System, admins, this user (owner), Local Service, plus the camera services' own SIDs.
        std::wstring sddl = L"D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;GRGW;;;LS)";
        for (const wchar_t* account : {L"NT SERVICE\\FrameServer", L"NT SERVICE\\FrameServerMonitor"}) {
            BYTE sid[SECURITY_MAX_SID_SIZE];
            DWORD sidSize = sizeof(sid);
            wchar_t domain[256];
            DWORD domainSize = 256;
            SID_NAME_USE use;
            if (LookupAccountNameW(nullptr, account, sid, &sidSize, domain, &domainSize, &use)) {
                LPWSTR text = nullptr;
                if (ConvertSidToStringSidW(sid, &text)) {
                    sddl += L"(A;;GRGW;;;" + std::wstring(text) + L")";
                    LocalFree(text);
                }
            }
        }
        PSECURITY_DESCRIPTOR sd = nullptr;
        if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.c_str(), SDDL_REVISION_1, &sd, nullptr)) return false;
        LocalFree(sd);
        shared_->sddl = sddl;
        return true;
    }

    static void AcceptLoop(std::shared_ptr<Shared> shared) {
        PSECURITY_DESCRIPTOR sd = nullptr;
        if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(shared->sddl.c_str(), SDDL_REVISION_1, &sd, nullptr)) return;
        SECURITY_ATTRIBUTES sa{sizeof(sa), sd, FALSE};
        HANDLE connected = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        bool first = true;
        while (connected && WaitForSingleObject(shared->stop, 0) != WAIT_OBJECT_0) {
            int slot = -1;
            for (int i = 0; i < static_cast<int>(kMaxPipeInstances); ++i) {
                bool expected = false;
                if (shared->slotUsed[i].compare_exchange_strong(expected, true)) {
                    slot = i;
                    break;
                }
            }
            if (slot < 0) {
                WaitForSingleObject(shared->stop, 500);
                continue;
            }
            const DWORD openMode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | (first ? FILE_FLAG_FIRST_PIPE_INSTANCE : 0);
            HANDLE pipe = CreateNamedPipeW(tsvcam::kPipeName, openMode,
                                           PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                                           kMaxPipeInstances, 1 << 20, 4096, 0, &sa);
            if (pipe == INVALID_HANDLE_VALUE) {
                shared->slotUsed[slot] = false;
                // Another process owns the name (an older TruongStream still closing); retry.
                WaitForSingleObject(shared->stop, 2000);
                continue;
            }
            first = false;
            OVERLAPPED ov{};
            ov.hEvent = connected;
            ResetEvent(connected);
            bool ok = ConnectNamedPipe(pipe, &ov) != 0;
            if (!ok) {
                const DWORD error = GetLastError();
                if (error == ERROR_PIPE_CONNECTED) {
                    ok = true;
                } else if (error == ERROR_IO_PENDING) {
                    HANDLE waits[] = {connected, shared->stop};
                    const DWORD which = WaitForMultipleObjects(2, waits, FALSE, INFINITE);
                    DWORD unused = 0;
                    if (which == WAIT_OBJECT_0) {
                        ok = GetOverlappedResult(pipe, &ov, &unused, FALSE) != 0;
                    } else {
                        CancelIoEx(pipe, &ov);
                        GetOverlappedResult(pipe, &ov, &unused, TRUE);
                    }
                }
            }
            if (!ok) {
                CloseHandle(pipe);
                shared->slotUsed[slot] = false;
                continue;
            }
            std::thread([shared, pipe, slot] { ServeClient(shared, pipe, slot); }).detach();
        }
        if (connected) CloseHandle(connected);
        LocalFree(sd);
    }

    static bool Io(HANDLE pipe, HANDLE event, HANDLE stop, bool write, void* buffer, DWORD length, DWORD timeoutMs) {
        auto* p = static_cast<uint8_t*>(buffer);
        while (length > 0) {
            OVERLAPPED ov{};
            ov.hEvent = event;
            ResetEvent(event);
            const BOOL ok = write ? WriteFile(pipe, p, length, nullptr, &ov) : ReadFile(pipe, p, length, nullptr, &ov);
            if (!ok && GetLastError() != ERROR_IO_PENDING) return false;
            HANDLE waits[] = {event, stop};
            const DWORD which = WaitForMultipleObjects(2, waits, FALSE, timeoutMs);
            DWORD moved = 0;
            if (which != WAIT_OBJECT_0) {
                CancelIoEx(pipe, &ov);
                GetOverlappedResult(pipe, &ov, &moved, TRUE);
                return false;
            }
            if (!GetOverlappedResult(pipe, &ov, &moved, FALSE) || moved == 0) return false;
            p += moved;
            length -= moved;
        }
        return true;
    }

    static void ServeClient(std::shared_ptr<Shared> shared, HANDLE pipe, int slot) {
        HANDLE event = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        std::vector<uint8_t> scaled;
        while (event) {
            tsvcam::FrameRequest req{};
            // The source asks for every frame it shows; a long silence means it went away.
            // The first four fields are the same in every protocol version. A source from
            // version 1 (installed before 60 fps came in, and possibly still loaded by Windows'
            // camera service) sends only those and gets the newest frame straight away.
            constexpr DWORD kHeaderSize = offsetof(tsvcam::FrameRequest, fps);
            if (!Io(pipe, event, shared->stop, false, &req, kHeaderSize, 15000)) break;
            const uint32_t version = req.version;
            if (version == tsvcam::kProtocolVersion) {
                if (!Io(pipe, event, shared->stop, false, reinterpret_cast<uint8_t*>(&req) + kHeaderSize,
                        sizeof(req) - kHeaderSize, 2000)) {
                    break;
                }
            } else if (version == 1) {
                req.fps = 30;
                req.waitMs = 0;
                req.lastSequence = 0;
            }
            if (req.magic != tsvcam::kMagic || (version != tsvcam::kProtocolVersion && version != 1) || req.width < 2 ||
                req.height < 2 || req.width > tsvcam::kMaxWidth || req.height > tsvcam::kMaxHeight ||
                (req.width & 1) || (req.height & 1)) {
                break;
            }
            shared->lastRequest[slot] = GetTickCount64();
            shared->requestedFps[slot] = std::min<uint32_t>(req.fps, 60);

            // Wait for the next frame after the one the source already has, so each frame goes
            // out once and as soon as it's ready; after the wait, send the newest there is.
            std::shared_ptr<const Frame> frame;
            {
                std::unique_lock<std::mutex> guard(shared->frameLock);
                const auto wait = std::chrono::milliseconds(std::min(req.waitMs, tsvcam::kMaxWaitMs));
                shared->frameReady.wait_for(guard, wait, [&] {
                    return shared->frame && shared->frame->sequence != req.lastSequence;
                });
                frame = shared->frame;
            }
            tsvcam::FrameReply reply{tsvcam::kMagic, version, req.width, req.height, 0, 0, 0};
            const std::vector<uint8_t>* payload = nullptr;
            if (frame) {
                if (frame->width == req.width && frame->height == req.height) {
                    payload = &frame->nv12;  // Same size: send it as is, no copy.
                } else {
                    ScaleNv12Fit(frame->nv12, frame->width, frame->height, req.width, req.height, scaled);
                    payload = &scaled;
                }
                reply.sequence = frame->sequence;
                reply.hasFrame = 1;
                reply.payloadLen = static_cast<uint32_t>(payload->size());
            }
            if (!Io(pipe, event, shared->stop, true, &reply, sizeof(reply), 2000)) break;
            if (payload && !Io(pipe, event, shared->stop, true, const_cast<uint8_t*>(payload->data()), reply.payloadLen, 2000)) break;
        }
        if (event) CloseHandle(event);
        DisconnectNamedPipe(pipe);
        CloseHandle(pipe);
        shared->lastRequest[slot] = 0;
        shared->requestedFps[slot] = 0;
        shared->slotUsed[slot] = false;
    }

    std::shared_ptr<Shared> shared_;
    std::thread accept_;
};

}  // namespace

class MfVirtualCamSink {
public:
    ~MfVirtualCamSink() { Stop(); }

    // Starts the frame server and the Windows virtual camera on a thread of its own (COM and
    // Media Foundation stay off the caller's thread). Safe to call again once running.
    HRESULT Start() {
        std::lock_guard<std::mutex> guard(lock_);
        if (running_) return S_OK;
        if (!WindowsBuildAtLeast(22000) || !FindCreateVirtualCamera()) return HRESULT_FROM_WIN32(ERROR_OLD_WIN_VERSION);
        HRESULT hr = server_.Start();
        if (FAILED(hr)) return hr;

        stopEvent_ = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        if (!stopEvent_) return HRESULT_FROM_WIN32(GetLastError());
        auto started = std::make_shared<std::promise<HRESULT>>();
        auto result = started->get_future();
        HANDLE stop = stopEvent_;
        cameraThread_ = std::thread([started, stop] { CameraThread(started, stop); });
        if (result.wait_for(std::chrono::seconds(20)) != std::future_status::ready) {
            hr = HRESULT_FROM_WIN32(ERROR_TIMEOUT);
        } else {
            hr = result.get();
        }
        if (FAILED(hr)) {
            SetEvent(stopEvent_);
            cameraThread_.join();
            CloseHandle(stopEvent_);
            stopEvent_ = nullptr;
            return hr;
        }
        running_ = true;
        return S_OK;
    }

    void Stop() {
        std::lock_guard<std::mutex> guard(lock_);
        if (stopEvent_) {
            SetEvent(stopEvent_);
            if (cameraThread_.joinable()) cameraThread_.join();
            CloseHandle(stopEvent_);
            stopEvent_ = nullptr;
        }
        server_.Stop();
        running_ = false;
    }

    bool Running() {
        std::lock_guard<std::mutex> guard(lock_);
        return running_;
    }

    FramePipeServer& Server() { return server_; }

private:
    static void CameraThread(std::shared_ptr<std::promise<HRESULT>> started, HANDLE stop) {
        const HRESULT init = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        HRESULT hr = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
        if (FAILED(hr)) {
            started->set_value(hr);
            if (SUCCEEDED(init)) CoUninitialize();
            return;
        }
#if TS_HAS_MF_VCAM_HEADER
        using FnCreateVirtualCam = HRESULT(WINAPI*)(MFVirtualCameraType, MFVirtualCameraLifetime, MFVirtualCameraAccess,
                                                    LPCWSTR, LPCWSTR, const GUID*, ULONG, IMFVirtualCamera**);
        auto create = reinterpret_cast<FnCreateVirtualCam>(FindCreateVirtualCamera());
        ComPtr<IMFVirtualCamera> camera;
        hr = create ? create(MFVirtualCameraType_SoftwareCameraSource, MFVirtualCameraLifetime_Session,
                             MFVirtualCameraAccess_CurrentUser, tsvcam::kFriendlyName, tsvcam::kSourceClsidString,
                             nullptr, 0, &camera)
                    : E_NOTIMPL;
        if (SUCCEEDED(hr)) hr = camera->Start(nullptr);
        started->set_value(hr);
        if (SUCCEEDED(hr)) {
            // The camera exists while this thread holds it, and goes away with the app.
            WaitForSingleObject(stop, INFINITE);
            camera->Remove();
        }
        if (camera) camera->Shutdown();
        camera.Reset();
#else
        (void)stop;
        started->set_value(E_NOTIMPL);
#endif
        MFShutdown();
        if (SUCCEEDED(init)) CoUninitialize();
    }

    std::mutex lock_;
    FramePipeServer server_;
    std::thread cameraThread_;
    HANDLE stopEvent_ = nullptr;
    bool running_ = false;
};

}  // namespace truongstream

extern "C" {

void* ts_win_vcam_create() {
    return new (std::nothrow) truongstream::MfVirtualCamSink();
}

int32_t ts_win_vcam_start(void* ptr) {
    if (!ptr) return E_POINTER;
    return static_cast<truongstream::MfVirtualCamSink*>(ptr)->Start();
}

void ts_win_vcam_stop(void* ptr) {
    if (ptr) static_cast<truongstream::MfVirtualCamSink*>(ptr)->Stop();
}

void ts_win_vcam_destroy(void* ptr) {
    delete static_cast<truongstream::MfVirtualCamSink*>(ptr);
}

bool ts_win_vcam_running(void* ptr) {
    return ptr && static_cast<truongstream::MfVirtualCamSink*>(ptr)->Running();
}

uint32_t ts_win_vcam_consumers(void* ptr) {
    if (!ptr) return 0;
    return static_cast<truongstream::MfVirtualCamSink*>(ptr)->Server().Consumers();
}

uint32_t ts_win_vcam_wanted_fps(void* ptr) {
    if (!ptr) return 0;
    return static_cast<truongstream::MfVirtualCamSink*>(ptr)->Server().WantedFps();
}

void ts_win_vcam_push_nv12(void* ptr, const uint8_t* y, size_t yLen, const uint8_t* uv, size_t uvLen, uint32_t width, uint32_t height) {
    if (!ptr || !y || !uv) return;
    static_cast<truongstream::MfVirtualCamSink*>(ptr)->Server().Push(y, yLen, uv, uvLen, width, height);
}

void ts_win_vcam_clear_frame(void* ptr) {
    if (ptr) static_cast<truongstream::MfVirtualCamSink*>(ptr)->Server().ClearFrame();
}

// Windows 11 (build 22000) or later, with MFCreateVirtualCamera available.
bool ts_win_vcam_os_supported() {
    return truongstream::WindowsBuildAtLeast(22000) && truongstream::FindCreateVirtualCamera() != nullptr;
}

// True when this version's DLL is in Program Files and registered as the camera source.
bool ts_win_vcam_installed() {
    const std::wstring path = truongstream::InstallPath();
    if (path.empty() || !truongstream::FileExists(path)) return false;
    return _wcsicmp(truongstream::RegisteredPath().c_str(), path.c_str()) == 0;
}

// Needs admin: copies the media source DLL to Program Files and registers its COM class.
int32_t ts_win_vcam_install(const uint8_t* dll, size_t length) {
    if (!dll || length < 1024) return E_INVALIDARG;
    const std::wstring dir = truongstream::InstallDirectory();
    if (dir.empty()) return E_FAIL;

    const int rc = SHCreateDirectoryExW(nullptr, dir.c_str(), nullptr);
    if (rc != ERROR_SUCCESS && rc != ERROR_ALREADY_EXISTS && rc != ERROR_FILE_EXISTS) return HRESULT_FROM_WIN32(rc);
    const std::wstring path = dir + L"\\" + truongstream::InstalledFileName();
    // Same version already there (perhaps in use by the camera service): keep it.
    if (!truongstream::FileExists(path)) {
        const HRESULT hr = truongstream::WriteFileAtomically(path, dll, length);
        if (FAILED(hr)) return hr;
    }

    HKEY clsid = nullptr;
    LONG status = RegCreateKeyExW(HKEY_LOCAL_MACHINE, truongstream::kClsidKey, 0, nullptr, 0,
                                  KEY_WRITE | KEY_WOW64_64KEY, nullptr, &clsid, nullptr);
    if (status != ERROR_SUCCESS) return HRESULT_FROM_WIN32(status);
    status = truongstream::SetString(clsid, nullptr, tsvcam::kFriendlyName);
    RegCloseKey(clsid);
    if (status != ERROR_SUCCESS) return HRESULT_FROM_WIN32(status);

    HKEY inproc = nullptr;
    status = RegCreateKeyExW(HKEY_LOCAL_MACHINE, truongstream::kInprocKey, 0, nullptr, 0,
                             KEY_WRITE | KEY_WOW64_64KEY, nullptr, &inproc, nullptr);
    if (status != ERROR_SUCCESS) return HRESULT_FROM_WIN32(status);
    status = truongstream::SetString(inproc, nullptr, path);
    if (status == ERROR_SUCCESS) status = truongstream::SetString(inproc, L"ThreadingModel", L"Both");
    RegCloseKey(inproc);
    if (status != ERROR_SUCCESS) return HRESULT_FROM_WIN32(status);

    truongstream::RemoveOlderVersions(dir);
    return S_OK;
}

// Runs this app again with the given arguments behind the Windows admin prompt and waits for
// it. Returns its exit code, or an HRESULT when it couldn't start (ERROR_CANCELLED when the
// prompt was declined).
int32_t ts_win_vcam_run_elevated(const wchar_t* exe, const wchar_t* args) {
    if (!exe || !args) return E_INVALIDARG;
    SHELLEXECUTEINFOW info{};
    info.cbSize = sizeof(info);
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
    info.lpVerb = L"runas";
    info.lpFile = exe;
    info.lpParameters = args;
    info.nShow = SW_HIDE;
    if (!ShellExecuteExW(&info)) return HRESULT_FROM_WIN32(GetLastError());
    if (!info.hProcess) return E_FAIL;
    const DWORD wait = WaitForSingleObject(info.hProcess, 120000);
    DWORD code = 1;
    if (wait == WAIT_OBJECT_0) GetExitCodeProcess(info.hProcess, &code);
    CloseHandle(info.hProcess);
    if (wait != WAIT_OBJECT_0) return HRESULT_FROM_WIN32(ERROR_TIMEOUT);
    return static_cast<int32_t>(code);
}

// True when the camera's COM registration or its Program Files folder is on this PC, from any
// version. Needs no admin.
bool ts_win_vcam_present() {
    if (!truongstream::RegisteredPath().empty()) return true;
    const std::wstring dir = truongstream::InstallDirectory();
    if (dir.empty()) return false;
    const DWORD attrs = GetFileAttributesW(dir.c_str());
    return attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY);
}

// Needs admin: removes the camera's COM registration and its DLLs, for an uninstall. A DLL the
// camera service still has loaded is deleted when Windows restarts.
int32_t ts_win_vcam_uninstall() {
    HKEY clsid = nullptr;
    LONG status = RegOpenKeyExW(HKEY_LOCAL_MACHINE, truongstream::kClsidKey, 0,
                                KEY_ALL_ACCESS | KEY_WOW64_64KEY, &clsid);
    if (status == ERROR_SUCCESS) {
        status = RegDeleteTreeW(clsid, nullptr);
        RegCloseKey(clsid);
        if (status == ERROR_SUCCESS) {
            status = RegDeleteKeyExW(HKEY_LOCAL_MACHINE, truongstream::kClsidKey, KEY_WOW64_64KEY, 0);
        }
    }
    if (status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND) return HRESULT_FROM_WIN32(status);

    const std::wstring dir = truongstream::InstallDirectory();
    if (dir.empty()) return S_OK;
    WIN32_FIND_DATAW data{};
    HANDLE find = FindFirstFileW((dir + L"\\*").c_str(), &data);
    if (find != INVALID_HANDLE_VALUE) {
        do {
            if (data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) continue;
            const std::wstring path = dir + L"\\" + data.cFileName;
            if (!DeleteFileW(path.c_str())) MoveFileExW(path.c_str(), nullptr, MOVEFILE_DELAY_UNTIL_REBOOT);
        } while (FindNextFileW(find, &data));
        FindClose(find);
    }
    // Program Files\TruongStream holds only this folder (the app installs per user).
    const std::wstring parent = dir.substr(0, dir.find_last_of(L'\\'));
    if (!RemoveDirectoryW(dir.c_str()) && GetLastError() != ERROR_FILE_NOT_FOUND) {
        MoveFileExW(dir.c_str(), nullptr, MOVEFILE_DELAY_UNTIL_REBOOT);
        MoveFileExW(parent.c_str(), nullptr, MOVEFILE_DELAY_UNTIL_REBOOT);
    } else {
        RemoveDirectoryW(parent.c_str());
    }
    return S_OK;
}

}  // extern "C"
#endif
