// Windows Portable Devices (WPD / IPortableDevice) raw PTP pass-through transport.
// Talks to the camera through Windows' own MTP/PTP driver, so no Zadig / WinUSB driver
// swap is needed on Windows 10/11.

#ifdef _WIN32
#include <windows.h>
#include <objbase.h>
#include <PortableDeviceApi.h>
#include <PortableDevice.h>
#include <WpdMtpExtensions.h>
#include <wrl/client.h>
#include <algorithm>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <cwchar>
#include <cwctype>
#include <string>
#include <vector>

#pragma comment(lib, "PortableDeviceGUIDs.lib")

namespace truongstream {

using Microsoft::WRL::ComPtr;

namespace {

// WPD objects here are free-threaded, so every thread that touches them joins the MTA once.
void EnsureComOnThisThread() {
    thread_local bool initialized = false;
    if (!initialized) {
        CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        initialized = true;
    }
}

constexpr uint16_t kOpenSession = 0x1002;
constexpr uint16_t kCloseSession = 0x1003;
constexpr uint16_t kResponseOk = 0x2001;
constexpr DWORD kMaxChunk = 4 * 1024 * 1024;

std::wstring Lower(std::wstring s) {
    std::transform(s.begin(), s.end(), s.begin(), [](wchar_t c) { return static_cast<wchar_t>(std::towlower(c)); });
    return s;
}

} // namespace

struct WpdPtpResult {
    uint16_t responseCode = 0;
    std::vector<uint32_t> responseParams;
    std::vector<uint8_t> data;
};

class WpdPtpTransport {
public:
    HRESULT OpenDevice(LPCWSTR deviceId) {
        HRESULT hr = CoCreateInstance(
            CLSID_PortableDeviceFTM, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&device_));
        if (FAILED(hr)) return hr;

        ComPtr<IPortableDeviceValues> clientInfo;
        hr = CoCreateInstance(
            CLSID_PortableDeviceValues, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&clientInfo));
        if (FAILED(hr)) return hr;

        clientInfo->SetStringValue(WPD_CLIENT_NAME, L"TruongStream");
        clientInfo->SetUnsignedIntegerValue(WPD_CLIENT_MAJOR_VERSION, 1);
        clientInfo->SetUnsignedIntegerValue(WPD_CLIENT_MINOR_VERSION, 0);
        clientInfo->SetUnsignedIntegerValue(WPD_CLIENT_SECURITY_QUALITY_OF_SERVICE, SECURITY_IMPERSONATION);

        return device_->Open(deviceId, clientInfo.Get());
    }

    void Close() {
        if (device_) {
            device_->Close();
            device_.Reset();
        }
    }

    // Windows' driver owns the PTP session, so session open/close are answered locally.
    HRESULT Execute(
        uint16_t opcode,
        const std::vector<uint32_t>& params,
        int dataPhase, // 0 = none, 1 = data from camera, 2 = data to camera
        const uint8_t* writeData,
        DWORD writeSize,
        WpdPtpResult& out) {
        if (!device_) return E_POINTER;
        if (opcode == kOpenSession || opcode == kCloseSession) {
            out.responseCode = kResponseOk;
            return S_OK;
        }
        if (dataPhase == 1) return ExecuteRead(opcode, params, out);
        if (dataPhase == 2) return ExecuteWrite(opcode, params, writeData, writeSize, out);

        ComPtr<IPortableDeviceValues> cmd;
        HRESULT hr = NewCommand(WPD_COMMAND_MTP_EXT_EXECUTE_COMMAND_WITHOUT_DATA_PHASE, cmd);
        if (FAILED(hr)) return hr;
        hr = SetOperation(cmd.Get(), opcode, params);
        if (FAILED(hr)) return hr;
        ComPtr<IPortableDeviceValues> results;
        hr = Send(cmd.Get(), results);
        if (FAILED(hr)) return hr;
        return ReadResponse(results.Get(), out);
    }

private:
    ComPtr<IPortableDevice> device_;

    static HRESULT NewCommand(const PROPERTYKEY& key, ComPtr<IPortableDeviceValues>& cmd) {
        HRESULT hr = CoCreateInstance(
            CLSID_PortableDeviceValues, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&cmd));
        if (FAILED(hr)) return hr;
        cmd->SetGuidValue(WPD_PROPERTY_COMMON_COMMAND_CATEGORY, key.fmtid);
        cmd->SetUnsignedIntegerValue(WPD_PROPERTY_COMMON_COMMAND_ID, key.pid);
        return S_OK;
    }

    static HRESULT SetOperation(IPortableDeviceValues* cmd, uint16_t opcode, const std::vector<uint32_t>& params) {
        cmd->SetUnsignedIntegerValue(WPD_PROPERTY_MTP_EXT_OPERATION_CODE, opcode);
        ComPtr<IPortableDevicePropVariantCollection> ptpParams;
        HRESULT hr = CoCreateInstance(
            CLSID_PortableDevicePropVariantCollection, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&ptpParams));
        if (FAILED(hr)) return hr;
        for (uint32_t p : params) {
            PROPVARIANT pv;
            PropVariantInit(&pv);
            pv.vt = VT_UI4;
            pv.ulVal = p;
            ptpParams->Add(&pv);
            PropVariantClear(&pv);
        }
        return cmd->SetIPortableDevicePropVariantCollectionValue(
            WPD_PROPERTY_MTP_EXT_OPERATION_PARAMS, ptpParams.Get());
    }

    HRESULT Send(IPortableDeviceValues* cmd, ComPtr<IPortableDeviceValues>& results) {
        HRESULT hr = device_->SendCommand(0, cmd, &results);
        if (FAILED(hr)) return hr;
        HRESULT driverHr = S_OK;
        if (SUCCEEDED(results->GetErrorValue(WPD_PROPERTY_COMMON_HRESULT, &driverHr)) && FAILED(driverHr)) {
            return driverHr;
        }
        return S_OK;
    }

    static HRESULT ReadResponse(IPortableDeviceValues* results, WpdPtpResult& out) {
        ULONG code = 0;
        HRESULT hr = results->GetUnsignedIntegerValue(WPD_PROPERTY_MTP_EXT_RESPONSE_CODE, &code);
        if (FAILED(hr)) return hr;
        out.responseCode = static_cast<uint16_t>(code);
        ComPtr<IPortableDevicePropVariantCollection> respParams;
        if (SUCCEEDED(results->GetIPortableDevicePropVariantCollectionValue(
                WPD_PROPERTY_MTP_EXT_RESPONSE_PARAMS, &respParams)) && respParams) {
            DWORD count = 0;
            respParams->GetCount(&count);
            for (DWORD i = 0; i < count; ++i) {
                PROPVARIANT pv;
                PropVariantInit(&pv);
                if (SUCCEEDED(respParams->GetAt(i, &pv))) {
                    out.responseParams.push_back(pv.vt == VT_UI4 ? pv.ulVal : 0);
                }
                PropVariantClear(&pv);
            }
        }
        return S_OK;
    }

    HRESULT EndTransfer(LPCWSTR context, WpdPtpResult& out) {
        ComPtr<IPortableDeviceValues> cmd;
        HRESULT hr = NewCommand(WPD_COMMAND_MTP_EXT_END_DATA_TRANSFER, cmd);
        if (FAILED(hr)) return hr;
        cmd->SetStringValue(WPD_PROPERTY_MTP_EXT_TRANSFER_CONTEXT, context);
        ComPtr<IPortableDeviceValues> results;
        hr = Send(cmd.Get(), results);
        if (FAILED(hr)) return hr;
        return ReadResponse(results.Get(), out);
    }

    HRESULT ExecuteRead(uint16_t opcode, const std::vector<uint32_t>& params, WpdPtpResult& out) {
        ComPtr<IPortableDeviceValues> cmd;
        HRESULT hr = NewCommand(WPD_COMMAND_MTP_EXT_EXECUTE_COMMAND_WITH_DATA_TO_READ, cmd);
        if (FAILED(hr)) return hr;
        hr = SetOperation(cmd.Get(), opcode, params);
        if (FAILED(hr)) return hr;
        ComPtr<IPortableDeviceValues> results;
        hr = Send(cmd.Get(), results);
        if (FAILED(hr)) return hr;

        LPWSTR context = nullptr;
        hr = results->GetStringValue(WPD_PROPERTY_MTP_EXT_TRANSFER_CONTEXT, &context);
        if (FAILED(hr) || !context) return FAILED(hr) ? hr : E_UNEXPECTED;
        ULONGLONG total = 0;
        results->GetUnsignedLargeIntegerValue(WPD_PROPERTY_MTP_EXT_TRANSFER_TOTAL_DATA_SIZE, &total);

        HRESULT readHr = S_OK;
        out.data.reserve(static_cast<size_t>(std::min<ULONGLONG>(total, 256ull * 1024 * 1024)));
        while (out.data.size() < total) {
            DWORD want = static_cast<DWORD>(std::min<ULONGLONG>(total - out.data.size(), kMaxChunk));
            ComPtr<IPortableDeviceValues> readCmd;
            readHr = NewCommand(WPD_COMMAND_MTP_EXT_READ_DATA, readCmd);
            if (FAILED(readHr)) break;
            readCmd->SetStringValue(WPD_PROPERTY_MTP_EXT_TRANSFER_CONTEXT, context);
            readCmd->SetUnsignedIntegerValue(WPD_PROPERTY_MTP_EXT_TRANSFER_NUM_BYTES_TO_READ, want);
            std::vector<BYTE> scratch(want);
            readCmd->SetBufferValue(WPD_PROPERTY_MTP_EXT_TRANSFER_DATA, scratch.data(), want);
            ComPtr<IPortableDeviceValues> readResults;
            readHr = Send(readCmd.Get(), readResults);
            if (FAILED(readHr)) break;
            BYTE* buf = nullptr;
            DWORD len = 0;
            ULONG got = 0;
            readResults->GetUnsignedIntegerValue(WPD_PROPERTY_MTP_EXT_TRANSFER_NUM_BYTES_READ, &got);
            if (SUCCEEDED(readResults->GetBufferValue(WPD_PROPERTY_MTP_EXT_TRANSFER_DATA, &buf, &len)) && buf) {
                DWORD take = std::min<DWORD>(got ? got : len, len);
                out.data.insert(out.data.end(), buf, buf + take);
                CoTaskMemFree(buf);
                if (take == 0) break;
            } else {
                break;
            }
        }

        // Always end the transfer, even after a failed read, so the driver frees the operation.
        HRESULT endHr = EndTransfer(context, out);
        CoTaskMemFree(context);
        if (FAILED(readHr)) return readHr;
        return endHr;
    }

    HRESULT ExecuteWrite(
        uint16_t opcode,
        const std::vector<uint32_t>& params,
        const uint8_t* data,
        DWORD size,
        WpdPtpResult& out) {
        ComPtr<IPortableDeviceValues> cmd;
        HRESULT hr = NewCommand(WPD_COMMAND_MTP_EXT_EXECUTE_COMMAND_WITH_DATA_TO_WRITE, cmd);
        if (FAILED(hr)) return hr;
        hr = SetOperation(cmd.Get(), opcode, params);
        if (FAILED(hr)) return hr;
        cmd->SetUnsignedLargeIntegerValue(WPD_PROPERTY_MTP_EXT_TRANSFER_TOTAL_DATA_SIZE, size);
        ComPtr<IPortableDeviceValues> results;
        hr = Send(cmd.Get(), results);
        if (FAILED(hr)) return hr;

        LPWSTR context = nullptr;
        hr = results->GetStringValue(WPD_PROPERTY_MTP_EXT_TRANSFER_CONTEXT, &context);
        if (FAILED(hr) || !context) return FAILED(hr) ? hr : E_UNEXPECTED;

        HRESULT writeHr = S_OK;
        DWORD sent = 0;
        while (sent < size) {
            DWORD chunk = std::min<DWORD>(size - sent, kMaxChunk);
            ComPtr<IPortableDeviceValues> writeCmd;
            writeHr = NewCommand(WPD_COMMAND_MTP_EXT_WRITE_DATA, writeCmd);
            if (FAILED(writeHr)) break;
            writeCmd->SetStringValue(WPD_PROPERTY_MTP_EXT_TRANSFER_CONTEXT, context);
            writeCmd->SetUnsignedIntegerValue(WPD_PROPERTY_MTP_EXT_TRANSFER_NUM_BYTES_TO_WRITE, chunk);
            writeCmd->SetBufferValue(
                WPD_PROPERTY_MTP_EXT_TRANSFER_DATA, const_cast<BYTE*>(data + sent), chunk);
            ComPtr<IPortableDeviceValues> writeResults;
            writeHr = Send(writeCmd.Get(), writeResults);
            if (FAILED(writeHr)) break;
            ULONG written = 0;
            writeResults->GetUnsignedIntegerValue(WPD_PROPERTY_MTP_EXT_TRANSFER_NUM_BYTES_WRITTEN, &written);
            if (written == 0) written = chunk;
            sent += written;
        }

        HRESULT endHr = EndTransfer(context, out);
        CoTaskMemFree(context);
        if (FAILED(writeHr)) return writeHr;
        return endHr;
    }
};

} // namespace truongstream

extern "C" {

uint32_t ts_win_wpd_probe() {
    truongstream::EnsureComOnThisThread();
    Microsoft::WRL::ComPtr<IPortableDeviceManager> mgr;
    if (FAILED(CoCreateInstance(
            CLSID_PortableDeviceManager, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&mgr)))) {
        return 0;
    }
    DWORD count = 0;
    if (FAILED(mgr->GetDevices(nullptr, &count))) {
        return 0;
    }
    return static_cast<uint32_t>(count);
}

// Opens the camera with this USB vendor and product id (product 0 = any) through Windows'
// own driver. Returns null when no such camera is listed there.
void* ts_win_wpd_open(uint16_t vendorId, uint16_t productId, const char* serial) {
    using namespace truongstream;
    EnsureComOnThisThread();
    ComPtr<IPortableDeviceManager> mgr;
    if (FAILED(CoCreateInstance(
            CLSID_PortableDeviceManager, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&mgr)))) {
        return nullptr;
    }
    mgr->RefreshDeviceList();
    DWORD count = 0;
    if (FAILED(mgr->GetDevices(nullptr, &count)) || count == 0) return nullptr;
    std::vector<LPWSTR> ids(count, nullptr);
    if (FAILED(mgr->GetDevices(ids.data(), &count))) return nullptr;

    wchar_t vidTag[16];
    wchar_t pidTag[16];
    swprintf(vidTag, 16, L"vid_%04x", static_cast<unsigned>(vendorId));
    swprintf(pidTag, 16, L"pid_%04x", static_cast<unsigned>(productId));
    std::wstring wantSerial;
    if (serial && *serial) {
        for (const char* c = serial; *c; ++c) {
            wantSerial.push_back(static_cast<wchar_t>(std::towlower(static_cast<unsigned char>(*c))));
        }
    }

    std::wstring chosen;
    for (DWORD i = 0; i < count; ++i) {
        if (!ids[i]) continue;
        std::wstring id = Lower(ids[i]);
        bool match = id.find(vidTag) != std::wstring::npos &&
                     (productId == 0 || id.find(pidTag) != std::wstring::npos);
        if (match) {
            bool serialMatch = !wantSerial.empty() && id.find(wantSerial) != std::wstring::npos;
            if (chosen.empty() || serialMatch) chosen = ids[i];
        }
    }
    for (DWORD i = 0; i < count; ++i) CoTaskMemFree(ids[i]);
    if (chosen.empty()) return nullptr;

    auto* transport = new WpdPtpTransport();
    if (FAILED(transport->OpenDevice(chosen.c_str()))) {
        delete transport;
        return nullptr;
    }
    return transport;
}

void ts_win_wpd_close(void* handle) {
    auto* transport = static_cast<truongstream::WpdPtpTransport*>(handle);
    if (!transport) return;
    truongstream::EnsureComOnThisThread();
    transport->Close();
    delete transport;
}

// Runs one PTP operation. dataPhase: 0 none, 1 data from camera, 2 data to camera.
// Data read from the camera is returned in a malloc'd buffer freed with ts_win_free_buffer.
// Returns the HRESULT (0 on success).
int32_t ts_win_wpd_command(
    void* handle,
    uint16_t opcode,
    const uint32_t* params,
    uint32_t paramCount,
    int32_t dataPhase,
    const uint8_t* writeData,
    uint32_t writeSize,
    uint8_t** outData,
    uint32_t* outLen,
    uint16_t* outResponse,
    uint32_t* outRespParams,
    uint32_t* outRespParamCount) {
    using namespace truongstream;
    if (outData) *outData = nullptr;
    if (outLen) *outLen = 0;
    if (outRespParamCount) *outRespParamCount = 0;
    auto* transport = static_cast<WpdPtpTransport*>(handle);
    if (!transport) return E_POINTER;
    EnsureComOnThisThread();

    std::vector<uint32_t> p;
    if (params && paramCount) p.assign(params, params + paramCount);
    WpdPtpResult result;
    HRESULT hr = transport->Execute(opcode, p, dataPhase, writeData, writeSize, result);
    if (FAILED(hr)) return hr;

    if (outResponse) *outResponse = result.responseCode;
    if (outRespParams && outRespParamCount) {
        uint32_t n = static_cast<uint32_t>(std::min<size_t>(result.responseParams.size(), 5));
        for (uint32_t i = 0; i < n; ++i) outRespParams[i] = result.responseParams[i];
        *outRespParamCount = n;
    }
    if (outData && outLen && !result.data.empty()) {
        auto* buf = static_cast<uint8_t*>(std::malloc(result.data.size()));
        if (!buf) return E_OUTOFMEMORY;
        std::memcpy(buf, result.data.data(), result.data.size());
        *outData = buf;
        *outLen = static_cast<uint32_t>(result.data.size());
    }
    return S_OK;
}

} // extern "C"
#endif
