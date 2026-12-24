import React, { useEffect, useRef, useState } from "react";
import { api } from "../api";
import type {
  CameraConfig,
  CaptureDeviceInfo,
  NdiDiscoveredSource,
  OnvifDiscoveredDevice,
  PtzConfig,
  VideoSourceConfig,
} from "../types";

interface Props {
  initialCamera?: CameraConfig | null;
  onClose: () => void;
  onCreate?: (cam: CameraConfig) => Promise<void>;
  onSave?: (cam: CameraConfig, isEdit: boolean) => Promise<void>;
  onDelete?: (cam: CameraConfig) => Promise<void>;
}

function initialSourceField(cam: CameraConfig | null | undefined) {
  const src = cam?.source;
  return {
    sourceKind: src?.kind ?? "ndi",
    ndiName: src?.kind === "ndi" ? src.source_name : "",
    usbId: src?.kind === "usb" ? src.device_id : "",
    usbDeviceName: src?.kind === "usb" ? src.device_name : "",
    usbWidth: src?.kind === "usb" ? src.width : 1280,
    usbHeight: src?.kind === "usb" ? src.height : 720,
    usbFps: src?.kind === "usb" ? src.fps : 30,
    onvifHost: src?.kind === "onvif" ? src.host : "192.168.1.50",
    onvifPort: src?.kind === "onvif" ? src.port : 80,
    onvifUser: src?.kind === "onvif" ? src.username : "admin",
    onvifPass: src?.kind === "onvif" ? src.password : "",
    rtspUrl:
      src?.kind === "rtsp"
        ? src.url
        : src?.kind === "onvif" && src.resolved_rtsp_url
          ? src.resolved_rtsp_url
          : "rtsp://192.168.1.50:554/stream1",
    whepUrl: src?.kind === "web_rtc" ? src.whep_url : "http://127.0.0.1:8889/cam1/whep",
    deckLinkIdx: src?.kind === "deck_link" ? src.device_index : 0,
  };
}

function initialPtzField(cam: CameraConfig | null | undefined) {
  const ptz = cam?.ptz;
  if (!ptz) {
    return { ptzKind: "ndi", ptzHost: "192.168.1.50", ptzPort: 5678, ptzUser: "admin", ptzPass: "", onvifProfileToken: null as string | null };
  }
  switch (ptz.protocol) {
    case "visca_ip_sony":
    case "visca_ip_raw_tcp":
    case "visca_ip_raw_udp":
    case "panasonic_aw":
      return { ptzKind: ptz.protocol, ptzHost: ptz.host, ptzPort: ptz.port, ptzUser: "admin", ptzPass: "", onvifProfileToken: null as string | null };
    case "onvif":
      return {
        ptzKind: ptz.protocol,
        ptzHost: ptz.host,
        ptzPort: ptz.port,
        ptzUser: ptz.username,
        ptzPass: ptz.password,
        onvifProfileToken: ptz.profile_token ?? null,
      };
    case "canon_xc":
      return {
        ptzKind: ptz.protocol,
        ptzHost: ptz.host,
        ptzPort: ptz.port,
        ptzUser: ptz.username,
        ptzPass: ptz.password,
        onvifProfileToken: null as string | null,
      };
    default:
      return { ptzKind: ptz.protocol, ptzHost: "192.168.1.50", ptzPort: 5678, ptzUser: "admin", ptzPass: "", onvifProfileToken: null as string | null };
  }
}

export const AddCameraModal: React.FC<Props> = ({
  initialCamera,
  onClose,
  onCreate,
  onSave,
  onDelete,
}) => {
  const isEdit = Boolean(initialCamera);
  const initSrc = initialSourceField(initialCamera);
  const initPtz = initialPtzField(initialCamera);
  const userTouchedPtz = useRef(false);

  const [name, setName] = useState(initialCamera?.name ?? "Camera 3");
  const [sourceKind, setSourceKind] = useState<string>(initSrc.sourceKind);

  // NDI discovery
  const [ndiSources, setNdiSources] = useState<NdiDiscoveredSource[]>([]);
  const [ndiScanning, setNdiScanning] = useState(false);
  const [ndiName, setNdiName] = useState(initSrc.ndiName);

  // USB / Capture discovery
  const [usbDevices, setUsbDevices] = useState<CaptureDeviceInfo[]>([]);
  const [usbScanning, setUsbScanning] = useState(false);
  const [usbId, setUsbId] = useState(initSrc.usbId);
  const [usbRes, setUsbRes] = useState(`${initSrc.usbWidth}x${initSrc.usbHeight}`);
  const [usbFps, setUsbFps] = useState(initSrc.usbFps);

  // ONVIF discovery & resolution
  const [onvifDevices, setOnvifDevices] = useState<OnvifDiscoveredDevice[]>([]);
  const [onvifScanning, setOnvifScanning] = useState(false);
  const [onvifHost, setOnvifHost] = useState(initSrc.onvifHost);
  const [onvifPortInput, setOnvifPortInput] = useState(String(initSrc.onvifPort));
  const [onvifUser, setOnvifUser] = useState(initSrc.onvifUser);
  const [onvifPass, setOnvifPass] = useState(initSrc.onvifPass);
  const [onvifProfileToken, setOnvifProfileToken] = useState<string | null>(initPtz.onvifProfileToken);
  const [onvifStatus, setOnvifStatus] = useState<string | null>(null);

  const [rtspUrl, setRtspUrl] = useState(initSrc.rtspUrl);
  const [whepUrl, setWhepUrl] = useState(initSrc.whepUrl);
  const [deckLinkIdx, setDeckLinkIdx] = useState(initSrc.deckLinkIdx);

  const [ptzKind, setPtzKind] = useState<string>(initPtz.ptzKind);
  const [ptzHost, setPtzHost] = useState(initPtz.ptzHost);
  const [ptzPortInput, setPtzPortInput] = useState(String(initPtz.ptzPort));
  const [ptzUser, setPtzUser] = useState(initPtz.ptzUser);
  const [ptzPass, setPtzPass] = useState(initPtz.ptzPass);

  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [confirmDelete, setConfirmDelete] = useState(false);

  const scanNdi = async (preserveExisting = false) => {
    setNdiScanning(true);
    try {
      const res = await api.discoverNdi();
      setNdiSources(res.sources);
      if (!preserveExisting && res.sources.length > 0 && !ndiName) {
        setNdiName(res.sources[0].name);
      }
    } catch {
      setNdiSources([]);
    } finally {
      setNdiScanning(false);
    }
  };

  const parsePort = (raw: string, fallback: number): number => {
    const n = Number(raw.trim());
    return Number.isInteger(n) && n >= 1 && n <= 65535 ? n : fallback;
  };

  const defaultPortForPtz = (kind: string): number => {
    if (kind === "visca_ip_sony") return 52381;
    if (kind === "visca_ip_raw_tcp") return 5678;
    if (kind === "visca_ip_raw_udp") return 1259;
    return 80;
  };

  const scanUsb = async (preserveExisting = false) => {
    setUsbScanning(true);
    try {
      const res = await api.discoverUsb();
      setUsbDevices(res.devices);
      if (!preserveExisting && !usbId && res.devices.length > 0) {
        setUsbId(res.devices[0].device_id);
        setName(res.devices[0].name);
        const w = Math.min(res.devices[0].max_width, 1920);
        const h = Math.min(res.devices[0].max_height, 1080);
        setUsbRes(`${w}x${h}`);
      }
    } catch {
      setUsbDevices([]);
    } finally {
      setUsbScanning(false);
    }
  };

  const scanOnvif = async (preserveExisting = false) => {
    setOnvifScanning(true);
    setOnvifStatus("Scanning LAN via WS-Discovery...");
    try {
      const res = await api.discoverOnvif();
      setOnvifDevices(res.devices);
      if (res.devices.length > 0) {
        if (!preserveExisting) {
          const first = res.devices[0];
          setOnvifHost(first.host);
          setOnvifPortInput(String(first.port));
          setPtzHost(first.host);
          setPtzPortInput(String(first.port));
          setName(first.name);
        }
        setOnvifStatus(`Found ${res.devices.length} ONVIF camera(s)`);
      } else {
        setOnvifStatus("No ONVIF cameras responded on LAN (enter IP manually below)");
      }
    } catch {
      setOnvifStatus("ONVIF LAN scan failed");
    } finally {
      setOnvifScanning(false);
    }
  };

  const resolveOnvif = async () => {
    setOnvifStatus("Querying ONVIF GetProfiles & GetStreamUri...");
    const resolvedPort = parsePort(onvifPortInput, 80);
    try {
      const info = await api.resolveOnvif({
        host: onvifHost.trim(),
        port: resolvedPort,
        username: onvifUser,
        password: onvifPass,
      });
      setOnvifProfileToken(info.profile_token);
      if (info.rtsp_uri) setRtspUrl(info.rtsp_uri);
      userTouchedPtz.current = true;
      setPtzKind("onvif");
      setPtzHost(onvifHost.trim());
      setPtzPortInput(String(resolvedPort));
      setPtzUser(onvifUser);
      setPtzPass(onvifPass);
      setOnvifStatus(`Resolved profile '${info.profile_token}'${info.rtsp_uri ? ` → ${info.rtsp_uri}` : ""}`);
    } catch (err) {
      setOnvifStatus(`Resolve failed: ${err instanceof Error ? err.message : String(err)}`);
    }
  };

  const handleSourceKindChange = (nextKind: string) => {
    setSourceKind(nextKind);
    if (!isEdit && !userTouchedPtz.current) {
      if (nextKind === "ndi") {
        setPtzKind("ndi");
      } else if (nextKind === "usb") {
        setPtzKind("none");
      } else if (nextKind === "onvif") {
        setPtzKind("onvif");
        setPtzPortInput("80");
      }
    }
    if (nextKind === "ndi") void scanNdi(isEdit);
    else if (nextKind === "usb") void scanUsb(isEdit);
    else if (nextKind === "onvif") void scanOnvif(isEdit);
  };

  useEffect(() => {
    if (sourceKind === "ndi") void scanNdi(isEdit);
    else if (sourceKind === "usb") void scanUsb(isEdit);
    else if (sourceKind === "onvif") void scanOnvif(isEdit);
    // Intentionally run non-destructive discovery once on mount (safe under React.StrictMode)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose]);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    setSaveError(null);
    setSaving(true);
    let source: VideoSourceConfig;
    switch (sourceKind) {
      case "ndi":
        source = { kind: "ndi", source_name: ndiName || "NDI Source", low_bandwidth: false };
        break;
      case "onvif":
        source = {
          kind: "onvif",
          host: onvifHost.trim(),
          port: parsePort(onvifPortInput, 80),
          username: onvifUser,
          password: onvifPass,
          resolved_rtsp_url: rtspUrl || null,
        };
        break;
      case "rtsp":
        source = { kind: "rtsp", url: rtspUrl, latency_ms: 25, prefer_tcp: true };
        break;
      case "web_rtc":
        source = { kind: "web_rtc", whep_url: whepUrl };
        break;
      case "usb": {
        const picked = usbDevices.find((d) => d.device_id === usbId);
        const [rw, rh] = usbRes.split("x").map((n) => Number(n));
        const width = Number.isFinite(rw) && rw >= 320 ? Math.min(rw, 1920) : Math.min(picked?.max_width ?? 1280, 1920);
        const height = Number.isFinite(rh) && rh >= 180 ? Math.min(rh, 1080) : Math.min(picked?.max_height ?? 720, 1080);
        source = {
          kind: "usb",
          device_id: usbId,
          device_name: picked?.name ?? (initSrc.usbDeviceName || name),
          width,
          height,
          fps: Math.max(5, Math.min(60, usbFps || 30)),
        };
        break;
      }
      case "deck_link":
        source = { kind: "deck_link", device_index: deckLinkIdx, connection: "auto", mode: "auto" };
        break;
      default:
        source = { kind: "test_pattern", pattern: "smpte", width: 1280, height: 720, fps: 30 };
        break;
    }

    const trimmedPtzHost = ptzHost.trim();
    const resolvedPtzPort = parsePort(ptzPortInput, defaultPortForPtz(ptzKind));
    let ptz: PtzConfig;
    switch (ptzKind) {
      case "ndi":
        ptz = { protocol: "ndi" };
        break;
      case "visca_ip_sony":
        ptz = { protocol: "visca_ip_sony", host: trimmedPtzHost, port: resolvedPtzPort };
        break;
      case "visca_ip_raw_tcp":
        ptz = { protocol: "visca_ip_raw_tcp", host: trimmedPtzHost, port: resolvedPtzPort };
        break;
      case "visca_ip_raw_udp":
        ptz = { protocol: "visca_ip_raw_udp", host: trimmedPtzHost, port: resolvedPtzPort };
        break;
      case "onvif":
        ptz = {
          protocol: "onvif",
          host: trimmedPtzHost,
          port: resolvedPtzPort,
          username: ptzUser,
          password: ptzPass,
          profile_token: onvifProfileToken,
        };
        break;
      case "canon_xc":
        ptz = { protocol: "canon_xc", host: trimmedPtzHost, port: resolvedPtzPort, username: ptzUser, password: ptzPass };
        break;
      case "panasonic_aw":
        ptz = { protocol: "panasonic_aw", host: trimmedPtzHost, port: resolvedPtzPort };
        break;
      case "mock":
        ptz = { protocol: "mock" };
        break;
      default:
        ptz = { protocol: "none" };
    }

    const camPayload: CameraConfig = initialCamera
      ? {
          ...initialCamera,
          name,
          source,
          ptz,
        }
      : {
          id: "00000000-0000-0000-0000-000000000000",
          name,
          enabled: true,
          source,
          ptz,
          ndi_output: {
            enabled: false,
            stream_name: `StageLock - ${name}`,
            include_color_adjustments: true,
          },
          framing: {
            auto_track_enabled: false,
            preset: "waist_up",
            rule_of_thirds: "center",
            auto_focus_enabled: true,
            focus_strategy: "one_push_af",
            deadzone_x: 0.08,
            deadzone_y: 0.06,
            deadzone_zoom: 0.12,
            max_speed: 0.65,
            tally_damping_enabled: true,
          },
          color: {
            white_balance_temp: 0,
            white_balance_tint: 0,
            exposure: 0,
            contrast: 1,
            saturation: 1,
            sharpness: 0,
            brightness: 0,
          },
          vmix: {},
          presets: [
            { slot: 1, name: "Wide" },
            { slot: 2, name: "Center" },
            { slot: 3, name: "Left" },
            { slot: 4, name: "Right" },
          ],
        };

    try {
      if (onSave) {
        await onSave(camPayload, isEdit);
      } else if (onCreate) {
        await onCreate(camPayload);
      }
      onClose();
    } catch (err) {
      setSaveError(err instanceof Error ? err.message : String(err));
    } finally {
      setSaving(false);
    }
  };

  const handleDeleteClick = async () => {
    if (!initialCamera || !onDelete) return;
    if (!confirmDelete) {
      setConfirmDelete(true);
      return;
    }
    setSaving(true);
    setSaveError(null);
    try {
      await onDelete(initialCamera);
      onClose();
    } catch (err) {
      setSaveError(err instanceof Error ? err.message : String(err));
    } finally {
      setSaving(false);
    }
  };

  const usbHasSavedOption = Boolean(usbId) && !usbDevices.some((d) => d.device_id === usbId);

  return (
    <div className="modal-backdrop">
      <form className="modal" onSubmit={handleSubmit}>
        <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
          <h3 style={{ margin: 0, fontSize: 15 }}>
            {isEdit ? `Edit Camera — ${initialCamera?.name}` : "Add Video Source / PTZ Camera"}
          </h3>
          <button type="button" className="btn small" onClick={onClose}>
            Close
          </button>
        </div>

        <div className="field">
          <label>Camera Name</label>
          <input type="text" value={name} onChange={(e) => setName(e.target.value)} required />
        </div>

        <div className="field">
          <label>Video Source Protocol</label>
          <select value={sourceKind} onChange={(e) => handleSourceKindChange(e.target.value)}>
            <option value="ndi">NDI® / NDI|HX Network Source</option>
            <option value="onvif">ONVIF Profile S/T (Auto-Discover + RTSP)</option>
            <option value="rtsp">RTSP / RTP IP Camera</option>
            <option value="usb">USB (UVC) / HDMI Dongle / Virtual Capture (vMix)</option>
            <option value="deck_link">Blackmagic DeckLink (SDI / HDMI)</option>
            <option value="web_rtc">WebRTC (WHEP) Stream</option>
            <option value="test_pattern">Synthetic Stage Test Pattern (Demo)</option>
          </select>
        </div>

        {sourceKind === "ndi" && (
          <div className="field">
            <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
              <label>NDI® Source</label>
              <button type="button" className="btn small" onClick={() => void scanNdi(false)} disabled={ndiScanning}>
                {ndiScanning ? "Scanning LAN..." : "Rescan NDI"}
              </button>
            </div>
            {ndiSources.length > 0 ? (
              <select
                value={ndiName}
                onChange={(e) => {
                  setNdiName(e.target.value);
                  if (!isEdit) setName(e.target.value);
                }}
              >
                {ndiName && !ndiSources.some((s) => s.name === ndiName) && (
                  <option value={ndiName}>{ndiName} (Saved)</option>
                )}
                {ndiSources.map((s) => (
                  <option key={s.name} value={s.name}>
                    {s.name} ({s.url_address})
                  </option>
                ))}
              </select>
            ) : (
              <input
                type="text"
                placeholder="MACHINE (NDI Stream Name)"
                value={ndiName}
                onChange={(e) => setNdiName(e.target.value)}
              />
            )}
          </div>
        )}

        {sourceKind === "onvif" && (
          <div className="section" style={{ gap: 8 }}>
            <div className="section-title">
              <span>ONVIF LAN Discovery &amp; Stream Resolver</span>
              <button type="button" className="btn small" onClick={() => void scanOnvif(false)} disabled={onvifScanning}>
                {onvifScanning ? "Scanning..." : "Scan ONVIF"}
              </button>
            </div>
            {onvifDevices.length > 0 && (
              <select
                value={`${onvifHost}:${onvifPortInput}`}
                onChange={(e) => {
                  const picked = onvifDevices.find((d) => `${d.host}:${d.port}` === e.target.value);
                  if (picked) {
                    setOnvifHost(picked.host);
                    setOnvifPortInput(String(picked.port));
                    setPtzHost(picked.host);
                    setPtzPortInput(String(picked.port));
                    if (!isEdit) setName(picked.name);
                  }
                }}
              >
                {onvifDevices.map((d) => (
                  <option key={d.xaddr} value={`${d.host}:${d.port}`}>
                    {d.name} ({d.host}:{d.port})
                  </option>
                ))}
              </select>
            )}
            <div style={{ display: "grid", gridTemplateColumns: "2fr 1fr", gap: 8 }}>
              <input type="text" placeholder="IP / Host" value={onvifHost} onChange={(e) => setOnvifHost(e.target.value)} />
              <input type="text" inputMode="numeric" placeholder="Port" value={onvifPortInput} onChange={(e) => setOnvifPortInput(e.target.value)} />
            </div>
            <div style={{ display: "grid", gridTemplateColumns: "1fr 1fr", gap: 8 }}>
              <input type="text" placeholder="Username" value={onvifUser} onChange={(e) => setOnvifUser(e.target.value)} />
              <input type="password" placeholder="Password" value={onvifPass} onChange={(e) => setOnvifPass(e.target.value)} />
            </div>
            <div style={{ display: "flex", gap: 8, alignItems: "center" }}>
              <button type="button" className="btn small active" onClick={resolveOnvif}>
                Resolve RTSP &amp; Profile
              </button>
              {onvifStatus && <span style={{ fontSize: 11, color: "#94a3b8" }}>{onvifStatus}</span>}
            </div>
            <input
              type="text"
              placeholder="Resolved RTSP URL"
              value={rtspUrl}
              onChange={(e) => setRtspUrl(e.target.value)}
            />
          </div>
        )}

        {sourceKind === "rtsp" && (
          <div className="field">
            <label>RTSP Stream URL</label>
            <input type="text" value={rtspUrl} onChange={(e) => setRtspUrl(e.target.value)} />
          </div>
        )}

        {sourceKind === "web_rtc" && (
          <div className="field">
            <label>WebRTC WHEP Endpoint URL</label>
            <input type="text" value={whepUrl} onChange={(e) => setWhepUrl(e.target.value)} />
          </div>
        )}

        {sourceKind === "usb" && (
          <div className="section" style={{ gap: 8 }}>
            <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
              <label style={{ fontSize: 11.5, color: "#94a3b8", fontWeight: 600 }}>Local Capture / USB Device</label>
              <button type="button" className="btn small" onClick={() => void scanUsb(false)} disabled={usbScanning}>
                {usbScanning ? "Scanning..." : "Rescan Capture"}
              </button>
            </div>
            {usbDevices.length > 0 ? (
              <select
                value={usbId}
                onChange={(e) => {
                  setUsbId(e.target.value);
                  const d = usbDevices.find((x) => x.device_id === e.target.value);
                  if (d) {
                    if (!isEdit) setName(d.name);
                    setUsbRes(`${Math.min(d.max_width, 1920)}x${Math.min(d.max_height, 1080)}`);
                  }
                }}
              >
                {usbHasSavedOption && (
                  <option value={usbId}>{initSrc.usbDeviceName || usbId} (Saved)</option>
                )}
                {usbDevices.map((d) => (
                  <option key={d.device_id} value={d.device_id}>
                    {d.name} ({d.max_width}×{d.max_height} · {d.api})
                  </option>
                ))}
              </select>
            ) : (
              <input
                type="text"
                placeholder="Device Path, Name, or 0 for default webcam"
                value={usbId}
                onChange={(e) => setUsbId(e.target.value)}
              />
            )}
            <div style={{ display: "grid", gridTemplateColumns: "1fr 1fr", gap: 8 }}>
              <div className="field">
                <label>Capture Resolution</label>
                <select value={usbRes} onChange={(e) => setUsbRes(e.target.value)}>
                  <option value="1920x1080">1920×1080 (1080p)</option>
                  <option value="1280x720">1280×720 (720p)</option>
                  <option value="960x540">960×540 (qHD)</option>
                  <option value="640x360">640×360 (Low Latency)</option>
                </select>
              </div>
              <div className="field">
                <label>Target FPS</label>
                <input
                  type="number"
                  min={5}
                  max={60}
                  value={usbFps}
                  onChange={(e) => setUsbFps(Number(e.target.value))}
                />
              </div>
            </div>
          </div>
        )}

        {sourceKind === "deck_link" && (
          <div className="field">
            <label>DeckLink Device Index</label>
            <input
              type="number"
              min={0}
              value={deckLinkIdx}
              onChange={(e) => setDeckLinkIdx(Number(e.target.value))}
            />
          </div>
        )}

        <div className="field">
          <label>PTZ Control Protocol</label>
          <select
            value={ptzKind}
            onChange={(e) => {
              const v = e.target.value;
              userTouchedPtz.current = true;
              setPtzKind(v);
              if (v === "visca_ip_sony") setPtzPortInput("52381");
              if (v === "visca_ip_raw_tcp") setPtzPortInput("5678");
              if (v === "visca_ip_raw_udp") setPtzPortInput("1259");
              if (v === "onvif" || v === "canon_xc" || v === "panasonic_aw") setPtzPortInput("80");
            }}
          >
            <option value="visca_ip_raw_tcp">VISCA over IP — Raw TCP (PTZOptics / BirdDog / Marshall, Port 5678)</option>
            <option value="visca_ip_sony">VISCA over IP — UDP w/ 8-byte Header (Sony / Modern PTZ, Port 52381)</option>
            <option value="visca_ip_raw_udp">VISCA over IP — Raw UDP (No Header, Default Port 1259)</option>
            <option value="ndi">NDI® Native PTZ</option>
            <option value="onvif">ONVIF Profile S/T (PTZ + Imaging)</option>
            <option value="canon_xc">Canon XC Protocol (CR-N100/300/500/700)</option>
            <option value="panasonic_aw">Panasonic AW Protocol (AW-UE / AW-HE)</option>
            <option value="mock">Simulated Mock PTZ</option>
            <option value="none">None (Fixed Camera)</option>
          </select>
        </div>

        {(ptzKind.startsWith("visca") || ptzKind === "onvif" || ptzKind === "canon_xc" || ptzKind === "panasonic_aw") && (
          <>
            <div style={{ display: "grid", gridTemplateColumns: "2fr 1fr", gap: 10 }}>
              <div className="field">
                <label>Camera IP / Host</label>
                <input
                  type="text"
                  value={ptzHost}
                  onChange={(e) => {
                    userTouchedPtz.current = true;
                    setPtzHost(e.target.value);
                  }}
                />
              </div>
              <div className="field">
                <label>Port</label>
                <input
                  type="text"
                  inputMode="numeric"
                  value={ptzPortInput}
                  onChange={(e) => {
                    userTouchedPtz.current = true;
                    setPtzPortInput(e.target.value);
                  }}
                />
              </div>
            </div>
            {(ptzKind === "onvif" || ptzKind === "canon_xc") && (
              <div style={{ display: "grid", gridTemplateColumns: "1fr 1fr", gap: 10 }}>
                <div className="field">
                  <label>Username</label>
                  <input type="text" value={ptzUser} onChange={(e) => setPtzUser(e.target.value)} />
                </div>
                <div className="field">
                  <label>Password</label>
                  <input type="password" value={ptzPass} onChange={(e) => setPtzPass(e.target.value)} />
                </div>
              </div>
            )}
          </>
        )}

        {saveError && (
          <div role="alert" style={{ fontSize: 12, color: "#fca5a5", background: "rgba(239,68,68,0.12)", border: "1px solid rgba(239,68,68,0.45)", borderRadius: 8, padding: "8px 10px" }}>
            Failed saving camera: {saveError}
          </div>
        )}

        <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 8, marginTop: 4 }}>
          <div>
            {isEdit && onDelete && (
              <button
                type="button"
                className="btn danger small"
                disabled={saving}
                onClick={() => void handleDeleteClick()}
              >
                {confirmDelete ? "Confirm Remove Camera" : "Remove Camera"}
              </button>
            )}
          </div>
          <div style={{ display: "flex", gap: 8 }}>
            <button type="button" className="btn" onClick={onClose} disabled={saving}>
              Cancel
            </button>
            <button type="submit" className="btn primary" disabled={saving}>
              {saving ? "Saving..." : isEdit ? "Save Changes" : "Add Camera"}
            </button>
          </div>
        </div>
      </form>
    </div>
  );
};
