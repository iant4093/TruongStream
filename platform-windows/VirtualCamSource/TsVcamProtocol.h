// Shared between the app (pipe server, MfVirtualCamSink.cpp) and the virtual camera media
// source DLL (pipe client, TsVirtualCamSource.cpp), which Windows loads into its camera
// service (Frame Server) and into apps such as Teams or Zoom.
#pragma once

#include <windows.h>
#include <cstdint>

namespace tsvcam {

constexpr wchar_t kPipeName[] = L"\\\\.\\pipe\\TruongStreamVirtualCamera";
constexpr wchar_t kFriendlyName[] = L"TruongStream Virtual Camera";
constexpr wchar_t kSourceClsidString[] = L"{8A2D5140-4A1E-4A92-9A54-7D83B8E01001}";
constexpr GUID kSourceClsid = {0x8a2d5140, 0x4a1e, 0x4a92, {0x9a, 0x54, 0x7d, 0x83, 0xb8, 0xe0, 0x10, 0x01}};

// Bump when the pipe protocol or the DLL changes in a way that needs it reinstalled. The
// installed DLL's file name carries it, so an app update only asks for the admin prompt
// again when this changes.
constexpr uint32_t kSourceVersion = 1;

constexpr uint32_t kMagic = 0x43565354;  // "TSVC"
constexpr uint32_t kProtocolVersion = 1;
constexpr uint32_t kMaxWidth = 3840;
constexpr uint32_t kMaxHeight = 2160;

#pragma pack(push, 1)
// Source -> app: "send me the newest frame as NV12 at this size".
struct FrameRequest {
    uint32_t magic;
    uint32_t version;
    uint32_t width;
    uint32_t height;
};

// App -> source, followed by payloadLen bytes of NV12 (width * height * 3 / 2) when hasFrame.
struct FrameReply {
    uint32_t magic;
    uint32_t version;
    uint32_t width;
    uint32_t height;
    uint64_t sequence;
    uint32_t hasFrame;
    uint32_t payloadLen;
};
#pragma pack(pop)

inline uint32_t Nv12Size(uint32_t width, uint32_t height) {
    return width * height + (width / 2) * (height / 2) * 2;
}

}  // namespace tsvcam
