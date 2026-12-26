# Star4Live cloud access — verified findings

Captured 2026-10-14 from the Star4Live web portal (`global.star4live.com/userWeb`, Uniview's
"EZCloud" platform rebranded for Alibi) with a signed-in account, by reading the portal's bundles
and making calls from the signed-in tab. Everything marked *verified* worked against the
"French Gables" NVR (ALI-NR640P-8, firmware NVR-B5301.43.30.C22912.260706) over the internet, with
no NVR address and no stored NVR password.

## Account

- API hosts: `https://global.star4live.com` and `https://os.star4live.com` both answer `/openapi/...`.
  The portal first asks which server owns the account:
  `POST /openapi/user/account/server/getbyloginname {"loginName": "<user>"}` → `data.serverAddress`,
  then uses `https://<serverAddress>` as the API base.
- Login: `POST /openapi/user/account/token/get`
  `{"username", "password": H, "clientId": "", "passwordVersion": 1, "clientName": "ucs-bs", "hardId", "platform"}`
  where `H = md5(m + m[0..8])` and `m = md5(password)` (lower-case hex). `hardId` is any stable
  client id; `platform` is the user-agent's parenthesised part. The response may ask for two-factor
  verification. The client reports that extra step and does not complete it: the portal's 2FA
  exchange was not verified on a live account.
- `serverAddress` from discovery and the relay URL must be HTTPS on `star4live.com` or
  `ezforview.com`.
- Every call: `POST`, JSON body, header `Authorization: <accessToken>` (no scheme). Responses are
  `{"code": 200, "message": "Success.", "data": ...}`; failures use other `code` values
  (1003 invalid parameter, 2004 bad credentials).

## Devices and channels (*verified*)

- `POST /openapi/device/list {"pageNo":1,"pageSize":50}` → `data.deviceList[]`:
  `deviceSerial, deviceName, deviceModel, deviceVersion, deviceType (1 = NVR), status (1 online),
  deviceUserName ("admin;viewer"), supportMultiChannel`.
- `POST /openapi/inner/device/channel/list {"deviceSerial","queryType":1,"pageStart":0,"pageSize":100}`
  → `data.total, data.channelList[]`: `channelNo, channelName, channelSn, status, channelType,
  softwareVersion`. Page until `total` is reached. The portal's camera tree always sends
  `queryType: 1`; its play list also drops `status == 0` and `channelType` radar. `queryType: 0`
  can keep listing a slot whose camera was deleted as an offline channel (read from the portal
  bundle 2026-11-05; the value's meaning is *inferred*).

## LAPI tunnel (*verified*)

`POST /openapi/device/lapi/invoke {"deviceSerial", "request": {"RequestURL": "/LAPI/V1.0/...", "Method": "GET"}}`
→ `data.response` is the NVR's own LAPI `Response` object (`ResponseCode`, `Data`, ...). Every LAPI
call in `docs/lapi-findings.md` works this way: device info, record search, record URLs, PTZ.
The portal falls back to `/openapi/prm/device/p2p/invoke` with the same body if this fails.

## Video relay (*verified* for live and playback)

1. Device WebSocket path: LAPI `GET /LAPI/V1.0/Network/WebSocketServer/URL` →
   `{"WSURL": "ws://127.0.0.1:80/webSocketServer", "WSSURL": "wss://127.0.0.1:443/webSocketServer"}`.
2. Relay: `POST /openapi/device/p2p/url/get {"deviceSerial","connectionProtocol":2}` →
   `data.url` = `https://turn-noplugin-os.ezforview.com/<session-uuid>?<query>`. Fetch a fresh one
   per connection.
3. Socket URL = `wss://<relay host>:<relay port>` + device path (`/webSocketServer`) + relay
   path + relay query. Playback uses the same URL (the portal replaces `video1` with `record1`,
   which does not occur in these URLs).
4. Credentials: `POST /openapi/device/network/nat/list {"deviceSerialList":[serial]}` →
   `deviceList[0].dynamicPasswordNew`, user `admin`. **It rotates every few minutes**: fetch it
   immediately before connecting.
5. Open the WebSocket with subprotocol **`rtsp`** (`control` and none are refused for this NVR,
   whose `WSCapability.SubProtocol` is `LAPI&RTSP`). The server first sends a text frame
   `{"errorCode":401,"detail":"Digest qop=auth,algorithm=MD5,realm=...,nonce=...,opaque=..."}`.
   Reply with a text frame
   `Authorization=Digest username="admin", realm, nonce, algorithm, uri="<socket URL>", response, qop, nc="00000000", cnonce, opaque` + `\r\n`,
   where `response = md5(md5(user:realm:pass) : nonce : 00000000 : cnonce : qop : md5("GET:" + socket URL))`.
   Success is `{"errorCode":0}`.
6. Then plain RTSP over text frames against the NVR's loopback URLs from LAPI
   (`rtsp://127.0.0.1:554/unicast/c2/s1/live`, `rtsp://127.0.0.1:554/c2/b<utc>/e<utc>/replay/s0/`):
   OPTIONS → DESCRIBE (401, RTSP digest with the same dynamic password) → SETUP
   `RTP/AVP/TCP;unicast;interleaved=0-1` → PLAY. Media arrives as **binary frames, each one
   standard RTSP interleaved packet** (`$`, channel, 16-bit length, RTP).
7. Replay honours `Scale: 8.000`: a 60 s main-stream clip arrived in about 13 s.

A newer firmware may report `WSCapability.SubProtocol` other than `LAPI&RTSP`; the portal then
wraps RTSP in `WSP/1.1 INIT|WRAP` frames (subprotocol `control`). Not needed for the NVRs seen so far.
