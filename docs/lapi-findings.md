# Alibi NVR LAPI — verified findings

Captured 2026-10-13 from `10.9.0.2` (ALI-NR323P-8, firmware `NVR-B3115.43.30.C22912.260706`,
built 2026-07-06), by reading the web UI bundles and making read-only calls through a logged-in
browser session. Everything below was observed on the live device unless marked *inferred*.

## Inventory on 10.9.0.2

- `System/DeviceInfo`: model ALI-NR323P-8, manufacturer "Alibi", serial 210235UCN03247000020.
- `Channels/System/DeviceInfos`: 20 channels, all `RLC-810A` firmware `v3.1.0.956_24022103`.
  No PTZ cameras on this site.
- `System/Time`: `TimeZone: "GMT-06:00"`, `DeviceTime` is a true UTC epoch.
- `Network/WebSocketServer/Capabilities`: `SubProtocolList: ["rtsp"]`. The no-plugin web player
  tunnels RTSP over `ws://<nvr>/webSocketServer`.

## Channel list with status (main-cgi)

There is no non-Private LAPI call that gives online state and camera type, so the web UI uses the
older CGI: `POST /cgi-bin/main-cgi`, digest URI `/cgi-bin/main-cgi`, form body
`json={"cmd":26,"szUserName":"<urlencoded user>","u32UserLoginHandle":<session nonce>}`.
Response `DetailChList[]`: `stResourceCode` (last 4 hex digits = channel number),
`szResourceName`, `u8bIsOnline`, `u8StreamNum`, `u8CameraType` (0 fixed, 1 PTZ, 2/3 fisheye),
`stIPAddress`. On 10.9.0.2 all 20 channels were online at 10.9.0.26 – 10.9.0.45.

The list can include slots with no camera bound, such as a PoE port whose camera was deleted,
as offline channels. The web UI's camera page reads `GET /LAPI/V1.0/Channels/System/ChannelDetailInfos`
→ `Data.DetailInfos[]`: `ID`, `Status` (0 offline, 1 online, 2 idle), `ChannelType` (0 IP,
1 analogue), `AccessProtocol`, `IsPoEPort`, `DeviceType`, and hides every `Status` 2 row
(`Static.ChannelStatus.Idle` in `config_*.js`, read 2026-11-05). *Verified* 2026-11-05 on French
Gables through the Star4Live LAPI tunnel: 5 of 46 slots were idle and dropping them matched the
NVR's own count of 41.

## Authentication

HTTP Digest, MD5, `qop=auth`, realm `NVRDVR`. Source: `index_*.js` `Login.HttpRequestHeaders`,
`common_*.js` `Utils.HttpRequestHeaders`.

1. `PUT /LAPI/V1.0/System/Security/Login` with no auth and cookie `WebLoginHandle=10081124`.
   The response carries `WWW-Authenticate`; after stripping quotes, field 4 (`split(",")[3]`) is
   `nonce=<integer>`.
2. Repeat the `PUT` with
   `Authorization: Digest username="u",realm="NVRDVR",qop="auth", nonce="N",algorithm="MD5",cnonce="C",nc="00000001",uri="/LAPI/...",response="R"`
   where `HA1 = md5(user:NVRDVR:password)` (plain password), `HA2 = md5(METHOD:uri)`,
   `R = md5(HA1:N:00000001:C:auth:HA2)`.
3. The same nonce is reused for every later request, with a fresh `cnonce` and `nc=00000001`.
   `uri` includes the query string.
4. `PUT /LAPI/V1.0/System/Security/KeepAlive` keeps the session open and **rotates the nonce**:
   it returns `Data.NextNonce`, and the old nonce stops working at once. The web UI copies it
   into `GLOBAL_INFO.stUserInfo.nonce`. `PUT .../Logout` ends the session.
5. A stale or wrong nonce gets **HTTP 599** with `ResponseCode 3`, `StatusCode 60031`,
   `"Not Authorized"` and an empty `Data`. No auth at all gets HTTP 200 with `StatusCode 401` and a
   fresh `WWW-Authenticate` challenge.

Bodies are JSON followed by `\r\n`. Every response is wrapped in
`{"Response": {"ResponseURL", "ResponseCode", "ResponseString", "StatusCode", "Data"}}`;
`StatusCode` 0 means success.

## Video

| Purpose | Request | Result |
|---|---|---|
| Live URL | `GET /LAPI/V1.0/Channels/{ch}/Media/Video/Streams/{0 main,1 sub}/LiveStreamURL?TransProtocol=tcp` | `rtsp://10.9.0.2:554/unicast/c1/s0/live` |
| Playback URL | `GET /LAPI/V1.0/Channels/{ch}/Media/Video/Streams/RecordURL?Begin={utc}&End={utc}` | `rtsp://10.9.0.2:554/c1/b{begin}/e{end}/replay/s0/` |

The web player sends `Range: clock=YYYYMMDDTHHMMSSZ-…Z` on playback and swaps `s0` for `s1` to
replay the sub stream. RTSP credentials are the NVR login.

Alibi VMS does not give those URLs to GStreamer or ffmpeg. It opens a loopback RTSP proxy, pins a
direct stream to the configured NVR host, and answers the NVR digest challenge itself. Clip
download then pulls that proxy over TCP interleaved and hands ffmpeg a local SDP file.

## Recording search

| Purpose | Request | Notes |
|---|---|---|
| Segments | `GET /LAPI/V1.0/Channels/{ch}/Media/Video/Streams/0/Records?Begin={utc}&End={utc}` | `RecordInfos: [{FileName, RecordType, RecordTypes2, Begin, End}]`; RecordType 128 = normal, 132 = 128 + motion (*inferred*) |
| Days with video | `GET /LAPI/V1.0/Channels/{ch}/Media/Video/Streams/0/Records/DailyDistribution?Year=Y&Month=M` | `DailyStatus: [0/1 × days]`, device-local days |
| Earliest | `POST /LAPI/V1.0/Channels/Media/Record/Earliest` body `{"Num":n,"ChannelList":[…]}` | `{"Earliest": utc}` |
| Latest | `POST /LAPI/V1.0/Channels/Media/Record/Latest` same body | `{"Latest": utc}` |

`Channels/Media/Video/Streams/EventRecords` and `RecordsForBackup` rejected guessed bodies
(65535 / 60006); the web UI itself searches through `/cgi-bin/main-cgi` cmd 78 instead.

## Download

The web UI's no-plugin download (`Main.NoPluginDownload`) is RTSP playback recorded in the
browser. `Media/Backup/Records` exports to a USB partition on the NVR
(`Storage/Backup/Partitions`), not to HTTP. The VMS therefore downloads by pulling the
playback RTSP URL and remuxing to MP4 without re-encoding.

## PTZ

`PUT /LAPI/V1.0/Channels/{ch}/PTZ/PTZCtrl` body `{"PTZCmd": code, "Para1": speed, "Para2": speed}`.
Codes (`Static.PtzCmd`): TILTUP 1026 / stop 1025, TILTDOWN 1028 / 1027, PANLEFT 1284 / 1283,
PANRIGHT 1282 / 1281, LEFTUP 1794, LEFTDOWN 1796, RIGHTUP 2050, RIGHTDOWN 2052,
ZOOMTELE 770 / 769, ZOOMWIDE 772 / 771, FOCUSNEAR 514 / 513, FOCUSFAR 516 / 515,
IRISOPEN 260 / 259, IRISCLOSE 258 / 257, ALLSTOP 2305, BRUSHON 2561, LIGHTON 2817,
INFRAREDON 3329.

Presets: `GET .../PTZ/Presets`, `PUT .../PTZ/Presets/{id}/Goto` (1-based id). Patrols:
`.../PTZ/Patrols/{id}/Start|Stop`. Click-to-zoom: `.../PTZ/AreaZoomIn`, `AreaZoomOut`, `Position3D`.
Only cameras with `u8CameraType == 1` get PTZ controls. Untested here: no PTZ on 10.9.0.2.

## Remote access

Alibi's own remote path is the star4live P2P cloud (`global.star4live.com`). The VMS bypasses it
and reaches each NVR by local IP over the SD-WAN.
