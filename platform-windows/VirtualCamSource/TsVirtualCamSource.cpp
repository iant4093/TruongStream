// TruongStream Virtual Camera media source.
//
// Built as its own DLL (truongstream_vcam.dll). Windows 11 loads it, through the COM class
// registered under HKLM, into its camera service (Frame Server, running as Local Service in
// session 0) and into the apps that use the camera. Each time a frame is wanted it asks the
// TruongStream app for the newest graded frame over a local named pipe, and shows a dark
// frame when the app has none.

#include <windows.h>
// Define the Media Foundation GUIDs used here in this file, so the DLL needs no GUID library
// beyond what the SDK always ships.
#include <initguid.h>
#include <ks.h>
#include <ksmedia.h>
#include <mfapi.h>
#include <mferror.h>
#include <mfidl.h>
#include <mfobjects.h>
#include <wrl/client.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstring>
#include <deque>
#include <mutex>
#include <new>
#include <thread>
#include <vector>

#include "TsVcamProtocol.h"

using Microsoft::WRL::ComPtr;

namespace {

std::atomic<long> g_objects{0};
std::atomic<long> g_locks{0};

// IKsControl, declared here so the DirectShow headers aren't needed.
// {28F54685-06FD-11D2-B27A-00A0C9223196}
const IID kIidKsControl = {0x28f54685, 0x06fd, 0x11d2, {0xb2, 0x7a, 0x00, 0xa0, 0xc9, 0x22, 0x31, 0x96}};

struct ITsKsControl : public IUnknown {
    virtual HRESULT STDMETHODCALLTYPE KsProperty(void* property, ULONG propertyLength, void* data, ULONG dataLength, ULONG* bytesReturned) = 0;
    virtual HRESULT STDMETHODCALLTYPE KsMethod(void* method, ULONG methodLength, void* data, ULONG dataLength, ULONG* bytesReturned) = 0;
    virtual HRESULT STDMETHODCALLTYPE KsEvent(void* event, ULONG eventLength, void* data, ULONG dataLength, ULONG* bytesReturned) = 0;
};

// Offered frame rates; apps pick one with the size. 30 comes first as the default.
constexpr UINT32 kRates[] = {30, 60};

struct FrameSize {
    UINT32 width;
    UINT32 height;
};
constexpr FrameSize kSizes[] = {{1920, 1080}, {1280, 720}};

// ---------------------------------------------------------------------------------------
// Pipe client: one request, one reply. Every wait is bounded so a stuck or closed app never
// stalls the camera service; after a failure it waits a second before trying again.
// ---------------------------------------------------------------------------------------
class PipeClient {
public:
    PipeClient() { event_ = CreateEventW(nullptr, TRUE, FALSE, nullptr); }
    ~PipeClient() {
        Close();
        if (event_) CloseHandle(event_);
    }

    // Fills dst (NV12, width x height) with the first frame newer than lastSequence (the app
    // waits up to tsvcam::kMaxWaitMs for one, then sends its newest) and returns true when the
    // app sent a frame. *sequence gets the frame's number.
    bool Fetch(UINT32 width, UINT32 height, UINT32 fps, uint64_t lastSequence, std::vector<uint8_t>& dst, uint64_t* sequence) {
        if (!event_) return false;
        if (pipe_ == INVALID_HANDLE_VALUE && !Connect()) return false;

        tsvcam::FrameRequest req{tsvcam::kMagic, tsvcam::kProtocolVersion, width, height, fps, tsvcam::kMaxWaitMs, lastSequence};
        tsvcam::FrameReply reply{};
        if (!Io(true, &req, sizeof(req)) || !Io(false, &reply, sizeof(reply))) {
            Fail();
            return false;
        }
        const uint32_t expected = tsvcam::Nv12Size(width, height);
        if (reply.magic != tsvcam::kMagic || reply.version != tsvcam::kProtocolVersion ||
            reply.width != width || reply.height != height ||
            reply.payloadLen != (reply.hasFrame ? expected : 0)) {
            Fail();
            return false;
        }
        if (!reply.hasFrame) return false;
        dst.resize(expected);
        if (!Io(false, dst.data(), expected)) {
            Fail();
            return false;
        }
        *sequence = reply.sequence;
        return true;
    }

    void Close() {
        if (pipe_ != INVALID_HANDLE_VALUE) {
            CloseHandle(pipe_);
            pipe_ = INVALID_HANDLE_VALUE;
        }
    }

private:
    bool Connect() {
        const ULONGLONG now = GetTickCount64();
        if (now < nextTry_) return false;
        // Identification only: the app can't act as the camera service with this handle.
        pipe_ = CreateFileW(tsvcam::kPipeName, GENERIC_READ | GENERIC_WRITE, 0, nullptr, OPEN_EXISTING,
                            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, nullptr);
        if (pipe_ == INVALID_HANDLE_VALUE) {
            nextTry_ = now + 1000;
            return false;
        }
        return true;
    }

    void Fail() {
        Close();
        nextTry_ = GetTickCount64() + 1000;
    }

    bool Io(bool write, void* buffer, DWORD length) {
        auto* p = static_cast<uint8_t*>(buffer);
        while (length > 0) {
            OVERLAPPED ov{};
            ov.hEvent = event_;
            ResetEvent(event_);
            const DWORD chunk = length;
            BOOL ok = write ? WriteFile(pipe_, p, chunk, nullptr, &ov) : ReadFile(pipe_, p, chunk, nullptr, &ov);
            if (!ok && GetLastError() != ERROR_IO_PENDING) return false;
            DWORD moved = 0;
            if (WaitForSingleObject(event_, 500) != WAIT_OBJECT_0) {
                CancelIoEx(pipe_, &ov);
                GetOverlappedResult(pipe_, &ov, &moved, TRUE);
                return false;
            }
            if (!GetOverlappedResult(pipe_, &ov, &moved, FALSE) || moved == 0) return false;
            p += moved;
            length -= moved;
        }
        return true;
    }

    HANDLE pipe_ = INVALID_HANDLE_VALUE;
    HANDLE event_ = nullptr;
    ULONGLONG nextTry_ = 0;
};

void FillPlaceholder(std::vector<uint8_t>& nv12, UINT32 width, UINT32 height) {
    const size_t ySize = static_cast<size_t>(width) * height;
    nv12.resize(tsvcam::Nv12Size(width, height));
    std::memset(nv12.data(), 24, ySize);
    std::memset(nv12.data() + ySize, 128, nv12.size() - ySize);
}

// Copies tightly packed NV12 into an MF 2D buffer, as NV12 or converted to YUY2.
HRESULT WriteFrame(IMFMediaBuffer* buffer, const std::vector<uint8_t>& nv12, UINT32 width, UINT32 height, bool yuy2) {
    ComPtr<IMF2DBuffer2> buffer2d;
    HRESULT hr = buffer->QueryInterface(IID_PPV_ARGS(&buffer2d));
    if (FAILED(hr)) return hr;
    BYTE* scan0 = nullptr;
    LONG pitch = 0;
    BYTE* start = nullptr;
    DWORD length = 0;
    hr = buffer2d->Lock2DSize(MF2DBuffer_LockFlags_Write, &scan0, &pitch, &start, &length);
    if (FAILED(hr)) return hr;

    const uint8_t* srcY = nv12.data();
    const uint8_t* srcUv = srcY + static_cast<size_t>(width) * height;
    const UINT32 uvStride = (width / 2) * 2;
    if (!yuy2) {
        for (UINT32 row = 0; row < height; ++row) {
            std::memcpy(scan0 + static_cast<ptrdiff_t>(row) * pitch, srcY + static_cast<size_t>(row) * width, width);
        }
        BYTE* dstUv = scan0 + static_cast<ptrdiff_t>(pitch) * height;
        for (UINT32 row = 0; row < height / 2; ++row) {
            std::memcpy(dstUv + static_cast<ptrdiff_t>(row) * pitch, srcUv + static_cast<size_t>(row) * uvStride, uvStride);
        }
    } else {
        for (UINT32 row = 0; row < height; ++row) {
            const uint8_t* y = srcY + static_cast<size_t>(row) * width;
            const uint8_t* uv = srcUv + static_cast<size_t>(row / 2) * uvStride;
            BYTE* dst = scan0 + static_cast<ptrdiff_t>(row) * pitch;
            for (UINT32 x = 0; x + 1 < width; x += 2) {
                dst[0] = y[x];
                dst[1] = uv[x];
                dst[2] = y[x + 1];
                dst[3] = uv[x + 1];
                dst += 4;
            }
        }
    }
    buffer2d->Unlock2D();
    // A new 2D buffer reports no data until its length is set, and readers skip empty samples.
    return buffer->SetCurrentLength(length);
}

HRESULT CreateVideoType(const GUID& subtype, UINT32 width, UINT32 height, UINT32 fps, IMFMediaType** out) {
    ComPtr<IMFMediaType> type;
    HRESULT hr = MFCreateMediaType(&type);
    if (FAILED(hr)) return hr;
    const bool yuy2 = subtype == MFVideoFormat_YUY2;
    const UINT32 sampleSize = yuy2 ? width * height * 2 : tsvcam::Nv12Size(width, height);
    type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
    type->SetGUID(MF_MT_SUBTYPE, subtype);
    MFSetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, width, height);
    MFSetAttributeRatio(type.Get(), MF_MT_FRAME_RATE, fps, 1);
    MFSetAttributeRatio(type.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
    type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
    type->SetUINT32(MF_MT_ALL_SAMPLES_INDEPENDENT, TRUE);
    type->SetUINT32(MF_MT_FIXED_SIZE_SAMPLES, TRUE);
    type->SetUINT32(MF_MT_SAMPLE_SIZE, sampleSize);
    type->SetUINT32(MF_MT_DEFAULT_STRIDE, yuy2 ? width * 2 : width);
    type->SetUINT32(MF_MT_AVG_BITRATE, sampleSize * 8 * fps);
    *out = type.Detach();
    return S_OK;
}

// MFCreateSensorProfile lives in mfsensorgroup.dll, which some Windows editions lack, so it's
// looked up at run time instead of being a hard import that would stop the DLL loading.
HRESULT CreateLegacySensorProfiles(IUnknown** out) {
    using FnCollection = HRESULT(WINAPI*)(IMFSensorProfileCollection**);
    using FnProfile = HRESULT(WINAPI*)(REFGUID, UINT32, LPCWSTR, IMFSensorProfile**);
    HMODULE mod = LoadLibraryExW(L"mfsensorgroup.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!mod) return HRESULT_FROM_WIN32(GetLastError());
    auto createCollection = reinterpret_cast<FnCollection>(GetProcAddress(mod, "MFCreateSensorProfileCollection"));
    auto createProfile = reinterpret_cast<FnProfile>(GetProcAddress(mod, "MFCreateSensorProfile"));
    if (!createCollection || !createProfile) return E_NOTIMPL;

    ComPtr<IMFSensorProfileCollection> collection;
    HRESULT hr = createCollection(&collection);
    if (FAILED(hr)) return hr;
    ComPtr<IMFSensorProfile> profile;
    hr = createProfile(KSCAMERAPROFILE_Legacy, 0, nullptr, &profile);
    if (FAILED(hr)) return hr;
    hr = profile->AddProfileFilter(0, L"((RES==;FRT<=60,1;SUT==))");
    if (FAILED(hr)) return hr;
    hr = collection->AddProfile(profile.Get());
    if (FAILED(hr)) return hr;
    return collection.CopyTo(out);
}

class TsSource;

// ---------------------------------------------------------------------------------------
// Stream
// ---------------------------------------------------------------------------------------
class TsStream final : public IMFMediaStream2, public ITsKsControl {
public:
    TsStream() { ++g_objects; }

    HRESULT Initialize(IMFMediaSource* source, IMFStreamDescriptor* descriptor) {
        source_ = source;
        descriptor_ = descriptor;
        return MFCreateEventQueue(&queue_);
    }

    // IUnknown
    STDMETHODIMP QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IMFMediaEventGenerator) ||
            riid == __uuidof(IMFMediaStream) || riid == __uuidof(IMFMediaStream2)) {
            *ppv = static_cast<IMFMediaStream2*>(this);
        } else if (riid == kIidKsControl) {
            *ppv = static_cast<ITsKsControl*>(this);
        } else {
            *ppv = nullptr;
            return E_NOINTERFACE;
        }
        AddRef();
        return S_OK;
    }
    STDMETHODIMP_(ULONG) AddRef() override { return ++ref_; }
    STDMETHODIMP_(ULONG) Release() override {
        const ULONG count = --ref_;
        if (count == 0) delete this;
        return count;
    }

    // IMFMediaEventGenerator
    STDMETHODIMP GetEvent(DWORD flags, IMFMediaEvent** event) override {
        ComPtr<IMFMediaEventQueue> queue;
        {
            std::lock_guard<std::mutex> guard(lock_);
            if (shutdown_) return MF_E_SHUTDOWN;
            queue = queue_;
        }
        return queue->GetEvent(flags, event);
    }
    STDMETHODIMP BeginGetEvent(IMFAsyncCallback* callback, IUnknown* state) override {
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        return queue_->BeginGetEvent(callback, state);
    }
    STDMETHODIMP EndGetEvent(IMFAsyncResult* result, IMFMediaEvent** event) override {
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        return queue_->EndGetEvent(result, event);
    }
    STDMETHODIMP QueueEvent(MediaEventType type, REFGUID extended, HRESULT status, const PROPVARIANT* value) override {
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        return queue_->QueueEventParamVar(type, extended, status, value);
    }

    // IMFMediaStream
    STDMETHODIMP GetMediaSource(IMFMediaSource** source) override {
        if (!source) return E_POINTER;
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        return source_.CopyTo(source);
    }
    STDMETHODIMP GetStreamDescriptor(IMFStreamDescriptor** descriptor) override {
        if (!descriptor) return E_POINTER;
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        return descriptor_.CopyTo(descriptor);
    }
    STDMETHODIMP RequestSample(IUnknown* token) override {
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        if (state_ != MF_STREAM_STATE_RUNNING) return MF_E_MEDIA_SOURCE_WRONGSTATE;
        if (pending_.size() >= 8) return MF_E_NOTACCEPTING;
        pending_.emplace_back(token);
        wake_.notify_all();
        return S_OK;
    }

    // IMFMediaStream2
    STDMETHODIMP SetStreamState(MF_STREAM_STATE value) override {
        {
            std::lock_guard<std::mutex> guard(lock_);
            if (shutdown_) return MF_E_SHUTDOWN;
            if (value == state_) return S_OK;
        }
        switch (value) {
        case MF_STREAM_STATE_RUNNING:
            return Start();
        case MF_STREAM_STATE_STOPPED:
            return Stop();
        case MF_STREAM_STATE_PAUSED: {
            std::lock_guard<std::mutex> guard(lock_);
            state_ = MF_STREAM_STATE_PAUSED;
            pending_.clear();
            return queue_->QueueEventParamVar(MEStreamPaused, GUID_NULL, S_OK, nullptr);
        }
        default:
            return E_INVALIDARG;
        }
    }
    STDMETHODIMP GetStreamState(MF_STREAM_STATE* value) override {
        if (!value) return E_POINTER;
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        *value = state_;
        return S_OK;
    }

    // IKsControl
    STDMETHODIMP KsProperty(void*, ULONG, void*, ULONG, ULONG*) override { return HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND); }
    STDMETHODIMP KsMethod(void*, ULONG, void*, ULONG, ULONG*) override { return HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND); }
    STDMETHODIMP KsEvent(void*, ULONG, void*, ULONG, ULONG*) override { return HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND); }

    HRESULT Start() {
        ComPtr<IMFMediaTypeHandler> handler;
        ComPtr<IMFMediaType> type;
        HRESULT hr = descriptor_->GetMediaTypeHandler(&handler);
        if (SUCCEEDED(hr)) hr = handler->GetCurrentMediaType(&type);
        if (FAILED(hr)) return hr;
        UINT32 width = 0, height = 0;
        MFGetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, &width, &height);
        GUID subtype = GUID_NULL;
        type->GetGUID(MF_MT_SUBTYPE, &subtype);
        if (width == 0 || height == 0 || width > tsvcam::kMaxWidth || height > tsvcam::kMaxHeight ||
            (width & 1) || (height & 1)) {
            return MF_E_INVALIDMEDIATYPE;
        }

        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        width_ = width;
        height_ = height;
        yuy2_ = subtype == MFVideoFormat_YUY2;
        UINT32 rateNum = 0, rateDen = 0;
        MFGetAttributeRatio(type.Get(), MF_MT_FRAME_RATE, &rateNum, &rateDen);
        fps_ = (rateNum > 0 && rateDen > 0) ? std::clamp<UINT32>(rateNum / rateDen, 1, 60) : 30;
        state_ = MF_STREAM_STATE_RUNNING;
        if (!worker_.joinable()) {
            stopWorker_ = false;
            worker_ = std::thread([this] { Run(); });
        }
        PROPVARIANT time;
        PropVariantInit(&time);
        time.vt = VT_I8;
        time.hVal.QuadPart = MFGetSystemTime();
        return queue_->QueueEventParamVar(MEStreamStarted, GUID_NULL, S_OK, &time);
    }

    HRESULT Stop() {
        std::thread worker;
        HRESULT hr = S_OK;
        {
            std::lock_guard<std::mutex> guard(lock_);
            if (shutdown_) return MF_E_SHUTDOWN;
            state_ = MF_STREAM_STATE_STOPPED;
            pending_.clear();
            stopWorker_ = true;
            wake_.notify_all();
            worker = std::move(worker_);
            hr = queue_->QueueEventParamVar(MEStreamStopped, GUID_NULL, S_OK, nullptr);
        }
        if (worker.joinable()) worker.join();
        return hr;
    }

    void Shutdown() {
        std::thread worker;
        {
            std::lock_guard<std::mutex> guard(lock_);
            if (shutdown_) return;
            shutdown_ = true;
            state_ = MF_STREAM_STATE_STOPPED;
            pending_.clear();
            stopWorker_ = true;
            wake_.notify_all();
            worker = std::move(worker_);
        }
        if (worker.joinable()) worker.join();
        std::lock_guard<std::mutex> guard(lock_);
        if (queue_) queue_->Shutdown();
        queue_.Reset();
        descriptor_.Reset();
        source_.Reset();
    }

private:
    ~TsStream() { --g_objects; }

    // Answers each sample request with the next new frame from the app, so every camera frame
    // goes out once, evenly spaced, at no more than the rate the reading app chose. Only this
    // thread talks to the app, and it closes the pipe when the stream stops, so the app sees
    // the camera as unused again.
    void Run() {
        using clock = std::chrono::steady_clock;
        PipeClient pipe;
        std::vector<uint8_t> frame;
        uint64_t lastSequence = 0;
        clock::time_point nextDue = clock::now();
        for (;;) {
            ComPtr<IUnknown> token;
            UINT32 width, height, fps;
            bool yuy2;
            {
                std::unique_lock<std::mutex> guard(lock_);
                wake_.wait(guard, [this] { return stopWorker_ || !pending_.empty(); });
                if (stopWorker_) break;
                wake_.wait_until(guard, nextDue, [this] { return stopWorker_; });
                if (stopWorker_) break;
                if (pending_.empty()) continue;
                token = pending_.front();
                pending_.pop_front();
                width = width_;
                height = height_;
                fps = fps_;
                yuy2 = yuy2_;
            }
            const auto interval = std::chrono::microseconds(1000000 / fps);

            uint64_t sequence = lastSequence;
            if (!pipe.Fetch(width, height, fps, lastSequence, frame, &sequence)) FillPlaceholder(frame, width, height);
            const bool fresh = sequence != lastSequence;
            lastSequence = sequence;
            // The app sets the pace: it hands over frames at the chosen rate, and the next
            // request waits for the next one. The floor, a little under one interval, only
            // keeps a faster sender from going over the rate. With no new frame (camera
            // asleep or unplugged) the last picture repeats at the chosen rate.
            nextDue = clock::now() + (fresh ? interval * 3 / 4 : interval);
            const LONGLONG frameDuration = 10000000LL / fps;

            ComPtr<IMFMediaBuffer> buffer;
            ComPtr<IMFSample> sample;
            HRESULT hr = MFCreate2DMediaBuffer(width, height, yuy2 ? MFVideoFormat_YUY2.Data1 : MFVideoFormat_NV12.Data1, FALSE, &buffer);
            if (SUCCEEDED(hr)) hr = WriteFrame(buffer.Get(), frame, width, height, yuy2);
            if (SUCCEEDED(hr)) hr = MFCreateSample(&sample);
            if (SUCCEEDED(hr)) hr = sample->AddBuffer(buffer.Get());
            if (SUCCEEDED(hr)) {
                sample->SetSampleTime(MFGetSystemTime());
                sample->SetSampleDuration(frameDuration);
                if (token) sample->SetUnknown(MFSampleExtension_Token, token.Get());
            }

            std::lock_guard<std::mutex> guard(lock_);
            if (stopWorker_ || shutdown_) break;
            if (SUCCEEDED(hr)) {
                queue_->QueueEventParamUnk(MEMediaSample, GUID_NULL, S_OK, sample.Get());
            } else {
                queue_->QueueEventParamVar(MEError, GUID_NULL, hr, nullptr);
            }
        }
        pipe.Close();
    }

    std::atomic<ULONG> ref_{1};
    std::mutex lock_;
    std::condition_variable wake_;
    ComPtr<IMFMediaEventQueue> queue_;
    ComPtr<IMFMediaSource> source_;
    ComPtr<IMFStreamDescriptor> descriptor_;
    std::deque<ComPtr<IUnknown>> pending_;
    std::thread worker_;
    bool stopWorker_ = false;
    bool shutdown_ = false;
    MF_STREAM_STATE state_ = MF_STREAM_STATE_STOPPED;
    UINT32 width_ = 1920;
    UINT32 height_ = 1080;
    UINT32 fps_ = 30;
    bool yuy2_ = false;
};

// ---------------------------------------------------------------------------------------
// Source
// ---------------------------------------------------------------------------------------
class TsSource final : public IMFMediaSourceEx, public IMFGetService, public ITsKsControl {
public:
    TsSource() { ++g_objects; }

    HRESULT Initialize(IMFAttributes* activateAttributes) {
        HRESULT hr = MFCreateEventQueue(&queue_);
        if (SUCCEEDED(hr)) hr = MFCreateAttributes(&attributes_, 4);
        if (FAILED(hr)) return hr;
        if (activateAttributes) activateAttributes->CopyAllItems(attributes_.Get());
        ComPtr<IUnknown> profiles;
        if (SUCCEEDED(CreateLegacySensorProfiles(&profiles))) {
            attributes_->SetUnknown(MF_DEVICEMFT_SENSORPROFILE_COLLECTION, profiles.Get());
        }

        std::vector<ComPtr<IMFMediaType>> types;
        for (const GUID& subtype : {MFVideoFormat_NV12, MFVideoFormat_YUY2}) {
            for (const FrameSize& size : kSizes) {
                for (const UINT32 fps : kRates) {
                    ComPtr<IMFMediaType> type;
                    hr = CreateVideoType(subtype, size.width, size.height, fps, &type);
                    if (FAILED(hr)) return hr;
                    types.push_back(type);
                }
            }
        }
        std::vector<IMFMediaType*> raw;
        for (auto& type : types) raw.push_back(type.Get());

        ComPtr<IMFStreamDescriptor> descriptor;
        hr = MFCreateStreamDescriptor(0, static_cast<DWORD>(raw.size()), raw.data(), &descriptor);
        if (FAILED(hr)) return hr;
        ComPtr<IMFMediaTypeHandler> handler;
        hr = descriptor->GetMediaTypeHandler(&handler);
        if (SUCCEEDED(hr)) hr = handler->SetCurrentMediaType(raw[0]);
        if (FAILED(hr)) return hr;
        descriptor->SetGUID(MF_DEVICESTREAM_STREAM_CATEGORY, PINNAME_VIDEO_CAPTURE);
        descriptor->SetUINT32(MF_DEVICESTREAM_STREAM_ID, 0);
        descriptor->SetUINT32(MF_DEVICESTREAM_FRAMESERVER_SHARED, 1);
        descriptor->SetUINT32(MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MFFrameSourceTypes_Color);

        IMFStreamDescriptor* descriptors[] = {descriptor.Get()};
        hr = MFCreatePresentationDescriptor(1, descriptors, &presentation_);
        if (SUCCEEDED(hr)) hr = presentation_->SelectStream(0);
        if (FAILED(hr)) return hr;

        stream_.Attach(new (std::nothrow) TsStream());
        if (!stream_) return E_OUTOFMEMORY;
        return stream_->Initialize(this, descriptor.Get());
    }

    // IUnknown
    STDMETHODIMP QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IMFMediaEventGenerator) ||
            riid == __uuidof(IMFMediaSource) || riid == __uuidof(IMFMediaSourceEx)) {
            *ppv = static_cast<IMFMediaSourceEx*>(this);
        } else if (riid == __uuidof(IMFGetService)) {
            *ppv = static_cast<IMFGetService*>(this);
        } else if (riid == kIidKsControl) {
            *ppv = static_cast<ITsKsControl*>(this);
        } else {
            *ppv = nullptr;
            return E_NOINTERFACE;
        }
        AddRef();
        return S_OK;
    }
    STDMETHODIMP_(ULONG) AddRef() override { return ++ref_; }
    STDMETHODIMP_(ULONG) Release() override {
        const ULONG count = --ref_;
        if (count == 0) delete this;
        return count;
    }

    // IMFMediaEventGenerator
    STDMETHODIMP GetEvent(DWORD flags, IMFMediaEvent** event) override {
        ComPtr<IMFMediaEventQueue> queue;
        {
            std::lock_guard<std::mutex> guard(lock_);
            if (shutdown_) return MF_E_SHUTDOWN;
            queue = queue_;
        }
        return queue->GetEvent(flags, event);
    }
    STDMETHODIMP BeginGetEvent(IMFAsyncCallback* callback, IUnknown* state) override {
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        return queue_->BeginGetEvent(callback, state);
    }
    STDMETHODIMP EndGetEvent(IMFAsyncResult* result, IMFMediaEvent** event) override {
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        return queue_->EndGetEvent(result, event);
    }
    STDMETHODIMP QueueEvent(MediaEventType type, REFGUID extended, HRESULT status, const PROPVARIANT* value) override {
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        return queue_->QueueEventParamVar(type, extended, status, value);
    }

    // IMFMediaSource
    STDMETHODIMP GetCharacteristics(DWORD* characteristics) override {
        if (!characteristics) return E_POINTER;
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        *characteristics = MFMEDIASOURCE_IS_LIVE;
        return S_OK;
    }
    STDMETHODIMP CreatePresentationDescriptor(IMFPresentationDescriptor** descriptor) override {
        if (!descriptor) return E_POINTER;
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        return presentation_->Clone(descriptor);
    }
    STDMETHODIMP Start(IMFPresentationDescriptor* descriptor, const GUID* timeFormat, const PROPVARIANT* startPosition) override {
        if (!descriptor || !startPosition) return E_INVALIDARG;
        if (timeFormat && *timeFormat != GUID_NULL) return MF_E_UNSUPPORTED_TIME_FORMAT;
        ComPtr<TsStream> stream;
        {
            std::lock_guard<std::mutex> guard(lock_);
            if (shutdown_) return MF_E_SHUTDOWN;
            if (started_) return MF_E_INVALID_STATE_TRANSITION;
            stream = stream_;
        }

        DWORD count = 0;
        HRESULT hr = descriptor->GetStreamDescriptorCount(&count);
        if (FAILED(hr)) return hr;
        bool selected = false;
        for (DWORD i = 0; i < count && !selected; ++i) {
            BOOL isSelected = FALSE;
            ComPtr<IMFStreamDescriptor> sd;
            hr = descriptor->GetStreamDescriptorByIndex(i, &isSelected, &sd);
            if (FAILED(hr)) return hr;
            DWORD id = 0;
            sd->GetStreamIdentifier(&id);
            if (isSelected && id == 0) selected = true;
        }

        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        if (selected) {
            const MediaEventType type = streamAnnounced_ ? MEUpdatedStream : MENewStream;
            hr = queue_->QueueEventParamUnk(type, GUID_NULL, S_OK, static_cast<IMFMediaStream2*>(stream.Get()));
            if (FAILED(hr)) return hr;
            streamAnnounced_ = true;
            hr = stream->Start();
            if (FAILED(hr)) return hr;
        }
        started_ = true;
        PROPVARIANT time;
        PropVariantInit(&time);
        time.vt = VT_I8;
        time.hVal.QuadPart = MFGetSystemTime();
        return queue_->QueueEventParamVar(MESourceStarted, GUID_NULL, S_OK, &time);
    }
    STDMETHODIMP Stop() override {
        ComPtr<TsStream> stream;
        {
            std::lock_guard<std::mutex> guard(lock_);
            if (shutdown_) return MF_E_SHUTDOWN;
            stream = stream_;
            started_ = false;
        }
        MF_STREAM_STATE state = MF_STREAM_STATE_STOPPED;
        if (SUCCEEDED(stream->GetStreamState(&state)) && state != MF_STREAM_STATE_STOPPED) stream->Stop();
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        PROPVARIANT time;
        PropVariantInit(&time);
        time.vt = VT_I8;
        time.hVal.QuadPart = MFGetSystemTime();
        return queue_->QueueEventParamVar(MESourceStopped, GUID_NULL, S_OK, &time);
    }
    STDMETHODIMP Pause() override {
        std::lock_guard<std::mutex> guard(lock_);
        return shutdown_ ? MF_E_SHUTDOWN : MF_E_INVALID_STATE_TRANSITION;
    }
    STDMETHODIMP Shutdown() override {
        ComPtr<TsStream> stream;
        {
            std::lock_guard<std::mutex> guard(lock_);
            if (shutdown_) return MF_E_SHUTDOWN;
            shutdown_ = true;
            stream = std::move(stream_);
        }
        if (stream) stream->Shutdown();
        std::lock_guard<std::mutex> guard(lock_);
        if (queue_) queue_->Shutdown();
        queue_.Reset();
        presentation_.Reset();
        return S_OK;
    }

    // IMFMediaSourceEx
    STDMETHODIMP GetSourceAttributes(IMFAttributes** attributes) override {
        if (!attributes) return E_POINTER;
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        return attributes_.CopyTo(attributes);
    }
    STDMETHODIMP GetStreamAttributes(DWORD streamId, IMFAttributes** attributes) override {
        if (!attributes) return E_POINTER;
        std::lock_guard<std::mutex> guard(lock_);
        if (shutdown_) return MF_E_SHUTDOWN;
        if (streamId != 0) return MF_E_INVALIDSTREAMNUMBER;
        ComPtr<IMFStreamDescriptor> sd;
        BOOL selected = FALSE;
        HRESULT hr = presentation_->GetStreamDescriptorByIndex(0, &selected, &sd);
        if (FAILED(hr)) return hr;
        return sd->QueryInterface(IID_PPV_ARGS(attributes));
    }
    // Frames are built in system memory, so a GPU device manager isn't needed.
    STDMETHODIMP SetD3DManager(IUnknown*) override {
        std::lock_guard<std::mutex> guard(lock_);
        return shutdown_ ? MF_E_SHUTDOWN : S_OK;
    }

    // IMFGetService
    STDMETHODIMP GetService(REFGUID, REFIID, void** ppv) override {
        if (ppv) *ppv = nullptr;
        return MF_E_UNSUPPORTED_SERVICE;
    }

    // IKsControl
    STDMETHODIMP KsProperty(void*, ULONG, void*, ULONG, ULONG*) override { return HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND); }
    STDMETHODIMP KsMethod(void*, ULONG, void*, ULONG, ULONG*) override { return HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND); }
    STDMETHODIMP KsEvent(void*, ULONG, void*, ULONG, ULONG*) override { return HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND); }

private:
    ~TsSource() { --g_objects; }

    std::atomic<ULONG> ref_{1};
    std::mutex lock_;
    ComPtr<IMFMediaEventQueue> queue_;
    ComPtr<IMFAttributes> attributes_;
    ComPtr<IMFPresentationDescriptor> presentation_;
    ComPtr<TsStream> stream_;
    bool started_ = false;
    bool streamAnnounced_ = false;
    bool shutdown_ = false;
};

// ---------------------------------------------------------------------------------------
// Activator: what CoCreateInstance on the registered CLSID returns. Its attribute store is
// handed to the source when Windows activates it.
// ---------------------------------------------------------------------------------------
#define TS_FORWARD_ATTRIBUTES(store)                                                                                          \
    STDMETHODIMP GetItem(REFGUID k, PROPVARIANT* v) override { return store->GetItem(k, v); }                              \
    STDMETHODIMP GetItemType(REFGUID k, MF_ATTRIBUTE_TYPE* t) override { return store->GetItemType(k, t); }                \
    STDMETHODIMP CompareItem(REFGUID k, REFPROPVARIANT v, BOOL* r) override { return store->CompareItem(k, v, r); }        \
    STDMETHODIMP Compare(IMFAttributes* a, MF_ATTRIBUTES_MATCH_TYPE m, BOOL* r) override { return store->Compare(a, m, r); } \
    STDMETHODIMP GetUINT32(REFGUID k, UINT32* v) override { return store->GetUINT32(k, v); }                               \
    STDMETHODIMP GetUINT64(REFGUID k, UINT64* v) override { return store->GetUINT64(k, v); }                               \
    STDMETHODIMP GetDouble(REFGUID k, double* v) override { return store->GetDouble(k, v); }                               \
    STDMETHODIMP GetGUID(REFGUID k, GUID* v) override { return store->GetGUID(k, v); }                                     \
    STDMETHODIMP GetStringLength(REFGUID k, UINT32* l) override { return store->GetStringLength(k, l); }                   \
    STDMETHODIMP GetString(REFGUID k, LPWSTR v, UINT32 c, UINT32* l) override { return store->GetString(k, v, c, l); }     \
    STDMETHODIMP GetAllocatedString(REFGUID k, LPWSTR* v, UINT32* l) override { return store->GetAllocatedString(k, v, l); } \
    STDMETHODIMP GetBlobSize(REFGUID k, UINT32* s) override { return store->GetBlobSize(k, s); }                           \
    STDMETHODIMP GetBlob(REFGUID k, UINT8* b, UINT32 c, UINT32* s) override { return store->GetBlob(k, b, c, s); }         \
    STDMETHODIMP GetAllocatedBlob(REFGUID k, UINT8** b, UINT32* s) override { return store->GetAllocatedBlob(k, b, s); }   \
    STDMETHODIMP GetUnknown(REFGUID k, REFIID i, LPVOID* p) override { return store->GetUnknown(k, i, p); }                \
    STDMETHODIMP SetItem(REFGUID k, REFPROPVARIANT v) override { return store->SetItem(k, v); }                            \
    STDMETHODIMP DeleteItem(REFGUID k) override { return store->DeleteItem(k); }                                           \
    STDMETHODIMP DeleteAllItems() override { return store->DeleteAllItems(); }                                             \
    STDMETHODIMP SetUINT32(REFGUID k, UINT32 v) override { return store->SetUINT32(k, v); }                                \
    STDMETHODIMP SetUINT64(REFGUID k, UINT64 v) override { return store->SetUINT64(k, v); }                                \
    STDMETHODIMP SetDouble(REFGUID k, double v) override { return store->SetDouble(k, v); }                                \
    STDMETHODIMP SetGUID(REFGUID k, REFGUID v) override { return store->SetGUID(k, v); }                                   \
    STDMETHODIMP SetString(REFGUID k, LPCWSTR v) override { return store->SetString(k, v); }                               \
    STDMETHODIMP SetBlob(REFGUID k, const UINT8* b, UINT32 c) override { return store->SetBlob(k, b, c); }                 \
    STDMETHODIMP SetUnknown(REFGUID k, IUnknown* u) override { return store->SetUnknown(k, u); }                           \
    STDMETHODIMP LockStore() override { return store->LockStore(); }                                                       \
    STDMETHODIMP UnlockStore() override { return store->UnlockStore(); }                                                   \
    STDMETHODIMP GetCount(UINT32* c) override { return store->GetCount(c); }                                               \
    STDMETHODIMP GetItemByIndex(UINT32 i, GUID* k, PROPVARIANT* v) override { return store->GetItemByIndex(i, k, v); }     \
    STDMETHODIMP CopyAllItems(IMFAttributes* d) override { return store->CopyAllItems(d); }

class TsActivate final : public IMFActivate {
public:
    TsActivate() { ++g_objects; }
    HRESULT Initialize() { return MFCreateAttributes(&attributes_, 2); }

    STDMETHODIMP QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IMFAttributes) || riid == __uuidof(IMFActivate)) {
            *ppv = static_cast<IMFActivate*>(this);
            AddRef();
            return S_OK;
        }
        *ppv = nullptr;
        return E_NOINTERFACE;
    }
    STDMETHODIMP_(ULONG) AddRef() override { return ++ref_; }
    STDMETHODIMP_(ULONG) Release() override {
        const ULONG count = --ref_;
        if (count == 0) delete this;
        return count;
    }

    TS_FORWARD_ATTRIBUTES(attributes_)

    STDMETHODIMP ActivateObject(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        *ppv = nullptr;
        ComPtr<TsSource> source;
        source.Attach(new (std::nothrow) TsSource());
        if (!source) return E_OUTOFMEMORY;
        HRESULT hr = source->Initialize(attributes_.Get());
        if (FAILED(hr)) {
            source->Shutdown();
            return hr;
        }
        return source->QueryInterface(riid, ppv);
    }
    // Windows owns the source's lifetime through IMFMediaSource::Shutdown.
    STDMETHODIMP ShutdownObject() override { return E_NOTIMPL; }
    STDMETHODIMP DetachObject() override { return E_NOTIMPL; }

private:
    ~TsActivate() { --g_objects; }
    std::atomic<ULONG> ref_{1};
    ComPtr<IMFAttributes> attributes_;
};

class TsClassFactory final : public IClassFactory {
public:
    STDMETHODIMP QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IClassFactory)) {
            *ppv = static_cast<IClassFactory*>(this);
            AddRef();
            return S_OK;
        }
        *ppv = nullptr;
        return E_NOINTERFACE;
    }
    STDMETHODIMP_(ULONG) AddRef() override { return 2; }
    STDMETHODIMP_(ULONG) Release() override { return 1; }

    STDMETHODIMP CreateInstance(IUnknown* outer, REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        *ppv = nullptr;
        if (outer) return CLASS_E_NOAGGREGATION;
        if (riid == __uuidof(IMFMediaSource) || riid == __uuidof(IMFMediaSourceEx)) {
            ComPtr<TsSource> source;
            source.Attach(new (std::nothrow) TsSource());
            if (!source) return E_OUTOFMEMORY;
            HRESULT hr = source->Initialize(nullptr);
            if (FAILED(hr)) {
                source->Shutdown();
                return hr;
            }
            return source->QueryInterface(riid, ppv);
        }
        ComPtr<TsActivate> activate;
        activate.Attach(new (std::nothrow) TsActivate());
        if (!activate) return E_OUTOFMEMORY;
        HRESULT hr = activate->Initialize();
        if (FAILED(hr)) return hr;
        return activate->QueryInterface(riid, ppv);
    }
    STDMETHODIMP LockServer(BOOL lock) override {
        if (lock) {
            ++g_locks;
        } else {
            --g_locks;
        }
        return S_OK;
    }
};

TsClassFactory g_factory;

HRESULT NextEvent(IMFMediaEventGenerator* generator, MediaEventType wanted, IMFMediaEvent** out) {
    const ULONGLONG deadline = GetTickCount64() + 5000;
    while (GetTickCount64() < deadline) {
        ComPtr<IMFMediaEvent> event;
        HRESULT hr = generator->GetEvent(MF_EVENT_FLAG_NO_WAIT, &event);
        if (hr == MF_E_NO_EVENTS_AVAILABLE) {
            Sleep(5);
            continue;
        }
        if (FAILED(hr)) return hr;
        MediaEventType type = MEUnknown;
        event->GetType(&type);
        HRESULT status = S_OK;
        event->GetStatus(&status);
        if (FAILED(status)) return status;
        if (type == wanted) {
            *out = event.Detach();
            return S_OK;
        }
    }
    return HRESULT_FROM_WIN32(ERROR_TIMEOUT);
}

// Distinct failure codes, so a failed self-test says which check failed.
HRESULT SelfTestStep(int step) {
    return MAKE_HRESULT(SEVERITY_ERROR, FACILITY_ITF, 0x7300 + step);
}

HRESULT RunSelfTest() {
    ComPtr<IMFActivate> activate;
    HRESULT hr = g_factory.CreateInstance(nullptr, IID_PPV_ARGS(&activate));
    if (FAILED(hr)) return hr;
    ComPtr<IMFMediaSourceEx> source;
    hr = activate->ActivateObject(IID_PPV_ARGS(&source));
    if (FAILED(hr)) return hr;

    ComPtr<IMFAttributes> streamAttributes;
    GUID category = GUID_NULL;
    hr = source->GetStreamAttributes(0, &streamAttributes);
    if (SUCCEEDED(hr)) hr = streamAttributes->GetGUID(MF_DEVICESTREAM_STREAM_CATEGORY, &category);
    if (SUCCEEDED(hr) && category != PINNAME_VIDEO_CAPTURE) hr = SelfTestStep(1);

    ComPtr<IMFPresentationDescriptor> pd;
    if (SUCCEEDED(hr)) hr = source->CreatePresentationDescriptor(&pd);
    PROPVARIANT start;
    PropVariantInit(&start);
    if (SUCCEEDED(hr)) hr = source->Start(pd.Get(), nullptr, &start);

    ComPtr<IMFMediaEvent> newStream;
    PROPVARIANT value;
    PropVariantInit(&value);
    ComPtr<IMFMediaStream> stream;
    if (SUCCEEDED(hr)) hr = NextEvent(source.Get(), MENewStream, &newStream);
    if (SUCCEEDED(hr)) hr = newStream->GetValue(&value);
    if (SUCCEEDED(hr)) hr = value.vt == VT_UNKNOWN && value.punkVal ? value.punkVal->QueryInterface(IID_PPV_ARGS(&stream)) : SelfTestStep(2);
    PropVariantClear(&value);

    ComPtr<IMFMediaEvent> started, sampleEvent;
    if (SUCCEEDED(hr)) hr = NextEvent(source.Get(), MESourceStarted, &started);
    if (SUCCEEDED(hr)) hr = stream->RequestSample(nullptr);
    if (SUCCEEDED(hr)) hr = NextEvent(stream.Get(), MEMediaSample, &sampleEvent);

    ComPtr<IMFSample> sample;
    PropVariantInit(&value);
    if (SUCCEEDED(hr)) hr = sampleEvent->GetValue(&value);
    if (SUCCEEDED(hr)) hr = value.vt == VT_UNKNOWN && value.punkVal ? value.punkVal->QueryInterface(IID_PPV_ARGS(&sample)) : SelfTestStep(3);
    PropVariantClear(&value);
    DWORD length = 0;
    if (SUCCEEDED(hr)) hr = sample->GetTotalLength(&length);
    if (SUCCEEDED(hr) && length < tsvcam::Nv12Size(1920, 1080)) hr = SelfTestStep(4);

    if (source) {
        source->Stop();
        source->Shutdown();
    }
    return hr;
}

}  // namespace

extern "C" {

STDAPI DllGetClassObject(REFCLSID clsid, REFIID riid, void** ppv) {
    if (!ppv) return E_POINTER;
    *ppv = nullptr;
    if (clsid != tsvcam::kSourceClsid) return CLASS_E_CLASSNOTAVAILABLE;
    return g_factory.QueryInterface(riid, ppv);
}

STDAPI DllCanUnloadNow() {
    return (g_objects.load() == 0 && g_locks.load() == 0) ? S_OK : S_FALSE;
}

// Used by the test suite: activates the source in this process, starts it and checks that
// it delivers a frame. Returns S_FALSE when Media Foundation isn't installed (Windows N or
// some Server editions).
HRESULT __stdcall TsVcamSelfTest() {
    const HRESULT init = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    if (FAILED(MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET))) {
        if (SUCCEEDED(init)) CoUninitialize();
        return S_FALSE;
    }
    const HRESULT hr = RunSelfTest();
    MFShutdown();
    if (SUCCEEDED(init)) CoUninitialize();
    return hr;
}

}  // extern "C"
