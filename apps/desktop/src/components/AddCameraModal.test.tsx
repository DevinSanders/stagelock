import React from "react";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { api } from "../api";
import { AddCameraModal } from "./AddCameraModal";

describe("AddCameraModal (all video & PTZ protocols, discovery happy & failure paths)", () => {
  it("discovers NDI sources, lets user pick one, and submits camera config", async () => {
    vi.spyOn(api, "discoverNdi").mockResolvedValue({
      available: true,
      sources: [
        { name: "STUDIO (CAM 1)", url_address: "10.0.0.10:5961" },
        { name: "STUDIO (CAM 2)", url_address: "10.0.0.11:5961" },
      ],
    });
    const onCreate = vi.fn().mockResolvedValue(undefined);
    const onClose = vi.fn();

    render(<AddCameraModal onClose={onClose} onCreate={onCreate} />);
    await waitFor(() => expect(screen.getByText(/STUDIO \(CAM 1\)/)).toBeInTheDocument());

    // Pick second NDI source -> updates name automatically
    const selects = screen.getAllByRole("combobox");
    fireEvent.change(selects[1], { target: { value: "STUDIO (CAM 2)" } });
    fireEvent.click(screen.getByRole("button", { name: "Add Camera" }));

    await waitFor(() => expect(onCreate).toHaveBeenCalledTimes(1));
    expect(onCreate.mock.calls[0][0].source).toEqual({
      kind: "ndi",
      source_name: "STUDIO (CAM 2)",
      low_bandwidth: false,
    });
    expect(onCreate.mock.calls[0][0].ptz).toEqual({ protocol: "ndi" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("handles ONVIF discovery, profile/RTSP resolution happy & failure paths, and PTZ credentials", async () => {
    vi.spyOn(api, "discoverNdi").mockRejectedValue(new Error("ndi offline"));
    vi.spyOn(api, "discoverOnvif").mockResolvedValue({
      devices: [
        { xaddr: "http://192.168.1.88/onvif", host: "192.168.1.88", port: 80, name: "PTZOptics 4K" },
        { xaddr: "http://192.168.1.89/onvif", host: "192.168.1.89", port: 8080, name: "BirdDog P200" },
      ],
    });
    vi.spyOn(api, "resolveOnvif")
      .mockRejectedValueOnce(new Error("HTTP 502: 401 Unauthorized"))
      .mockResolvedValueOnce({
        media_xaddr: "http://192.168.1.89:8080/media",
        ptz_xaddr: "http://192.168.1.89:8080/ptz",
        profile_token: "Profile_Main",
        rtsp_uri: "rtsp://192.168.1.89:554/main",
      });

    const onCreate = vi.fn().mockResolvedValue(undefined);
    render(<AddCameraModal onClose={vi.fn()} onCreate={onCreate} />);

    const sourceSelect = screen.getAllByRole("combobox")[0];
    fireEvent.change(sourceSelect, { target: { value: "onvif" } });

    await waitFor(() => expect(screen.getByText(/Found 2 ONVIF camera/i)).toBeInTheDocument());

    // Pick second ONVIF camera
    const onvifDropdown = screen.getAllByRole("combobox")[1];
    fireEvent.change(onvifDropdown, { target: { value: "192.168.1.89:8080" } });

    // First resolve fails (401) -> displays clear error message
    fireEvent.click(screen.getByRole("button", { name: /Resolve RTSP & Profile/i }));
    await waitFor(() => expect(screen.getByText(/Resolve failed: HTTP 502: 401 Unauthorized/)).toBeInTheDocument());

    // Enter password & resolve succeeds
    fireEvent.change(screen.getAllByPlaceholderText("Password")[0], { target: { value: "secret" } });
    fireEvent.click(screen.getByRole("button", { name: /Resolve RTSP & Profile/i }));
    await waitFor(() => expect(screen.getByText(/Resolved profile 'Profile_Main'/)).toBeInTheDocument());

    fireEvent.click(screen.getByRole("button", { name: "Add Camera" }));
    await waitFor(() => expect(onCreate).toHaveBeenCalledTimes(1));
    expect(onCreate.mock.calls[0][0].source).toMatchObject({
      kind: "onvif",
      host: "192.168.1.89",
      port: 8080,
      resolved_rtsp_url: "rtsp://192.168.1.89:554/main",
    });
    expect(onCreate.mock.calls[0][0].ptz).toMatchObject({
      protocol: "onvif",
      profile_token: "Profile_Main",
    });
  });

  it("supports USB, RTSP, WebRTC, DeckLink, TestPattern sources and all PTZ protocols + empty discovery failure", async () => {
    vi.spyOn(api, "discoverNdi").mockResolvedValue({ available: false, sources: [] });
    vi.spyOn(api, "discoverUsb")
      .mockResolvedValueOnce({
        devices: [
          { device_id: "usb-0", name: "CamLink 4K", api: "mediafoundation", max_width: 3840, max_height: 2160 },
          { device_id: "usb-1", name: "vMix Video", api: "mediafoundation", max_width: 1920, max_height: 1080 },
        ],
      })
      .mockRejectedValueOnce(new Error("usb scan err"));
    vi.spyOn(api, "discoverOnvif")
      .mockResolvedValueOnce({ devices: [] })
      .mockRejectedValueOnce(new Error("ws-discovery err"));

    const onCreate = vi.fn().mockResolvedValue(undefined);
    render(<AddCameraModal onClose={vi.fn()} onCreate={onCreate} />);

    const sourceSelect = screen.getAllByRole("combobox")[0];

    // USB happy path + device switch + submit (capped to 1920x1080)
    fireEvent.change(sourceSelect, { target: { value: "usb" } });
    await waitFor(() => expect(screen.getByText(/CamLink 4K/)).toBeInTheDocument());
    fireEvent.change(screen.getAllByRole("combobox")[1], { target: { value: "usb-1" } });
    fireEvent.click(screen.getByRole("button", { name: "Rescan Capture" })); // triggers error branch safely
    fireEvent.click(screen.getByRole("button", { name: "Add Camera" }));
    await waitFor(() => expect(onCreate).toHaveBeenCalledTimes(1));
    expect(onCreate.mock.calls[0][0].source).toMatchObject({ kind: "usb", device_id: "usb-1" });

    // RTSP + VISCA Sony UDP
    fireEvent.change(sourceSelect, { target: { value: "rtsp" } });
    fireEvent.change(screen.getByDisplayValue("rtsp://192.168.1.50:554/stream1"), {
      target: { value: "rtsp://10.0.0.9/live" },
    });
    const ptzSelect = () => screen.getAllByRole("combobox")[screen.getAllByRole("combobox").length - 1];
    fireEvent.change(ptzSelect(), { target: { value: "visca_ip_sony" } });
    fireEvent.click(screen.getByRole("button", { name: "Add Camera" }));
    await waitFor(() => expect(onCreate).toHaveBeenCalledTimes(2));
    expect(onCreate.mock.calls[1][0].ptz).toMatchObject({ protocol: "visca_ip_sony", port: 52381 });

    // WebRTC + VISCA Raw TCP
    fireEvent.change(sourceSelect, { target: { value: "web_rtc" } });
    fireEvent.change(ptzSelect(), { target: { value: "visca_ip_raw_tcp" } });
    fireEvent.click(screen.getByRole("button", { name: "Add Camera" }));
    await waitFor(() => expect(onCreate).toHaveBeenCalledTimes(3));
    expect(onCreate.mock.calls[2][0].source).toMatchObject({ kind: "web_rtc" });
    expect(onCreate.mock.calls[2][0].ptz).toMatchObject({ protocol: "visca_ip_raw_tcp", port: 5678 });

    // DeckLink + VISCA Raw UDP
    fireEvent.change(sourceSelect, { target: { value: "deck_link" } });
    fireEvent.change(ptzSelect(), { target: { value: "visca_ip_raw_udp" } });
    fireEvent.click(screen.getByRole("button", { name: "Add Camera" }));
    await waitFor(() => expect(onCreate).toHaveBeenCalledTimes(4));
    expect(onCreate.mock.calls[3][0].source).toMatchObject({ kind: "deck_link", device_index: 0 });
    expect(onCreate.mock.calls[3][0].ptz).toMatchObject({ protocol: "visca_ip_raw_udp", port: 1259 });

    // TestPattern + Canon XC + Panasonic AW + Mock
    fireEvent.change(sourceSelect, { target: { value: "test_pattern" } });
    fireEvent.change(ptzSelect(), { target: { value: "canon_xc" } });
    fireEvent.click(screen.getByRole("button", { name: "Add Camera" }));
    await waitFor(() => expect(onCreate).toHaveBeenCalledTimes(5));
    expect(onCreate.mock.calls[4][0].ptz).toMatchObject({ protocol: "canon_xc", port: 80 });

    fireEvent.change(ptzSelect(), { target: { value: "panasonic_aw" } });
    fireEvent.click(screen.getByRole("button", { name: "Add Camera" }));
    await waitFor(() => expect(onCreate).toHaveBeenCalledTimes(6));
    expect(onCreate.mock.calls[5][0].ptz).toMatchObject({ protocol: "panasonic_aw", port: 80 });

    fireEvent.change(ptzSelect(), { target: { value: "mock" } });
    fireEvent.click(screen.getByRole("button", { name: "Add Camera" }));
    await waitFor(() => expect(onCreate).toHaveBeenCalledTimes(7));
    expect(onCreate.mock.calls[6][0].ptz).toEqual({ protocol: "mock" });

    // ONVIF empty & error status
    fireEvent.change(sourceSelect, { target: { value: "onvif" } });
    await waitFor(() => expect(screen.getByText(/No ONVIF cameras responded/i)).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Scan ONVIF" }));
    await waitFor(() => expect(screen.getByText("ONVIF LAN scan failed")).toBeInTheDocument());
  });

  it("edits an existing USB camera without clobbering fields, ignores stray backdrop clicks, surfaces save errors, and supports 2-click delete", async () => {
    vi.spyOn(api, "discoverUsb").mockResolvedValue({
      devices: [
        {
          device_id: "\\\\?\\usb#vid_04b4#global",
          name: "Cyt-FX4",
          api: "mediafoundation",
          max_width: 1920,
          max_height: 1080,
        },
      ],
    });
    const onSave = vi
      .fn()
      .mockRejectedValueOnce(new Error("HTTP 500: DB locked"))
      .mockResolvedValueOnce(undefined);
    const onDelete = vi
      .fn()
      .mockRejectedValueOnce(new Error("HTTP 500: Remove failed"))
      .mockResolvedValueOnce(undefined);
    const onClose = vi.fn();

    const existing = {
      id: "cam-usb-1",
      name: "Stage USB Cam",
      enabled: true,
      source: {
        kind: "usb" as const,
        device_id: "\\\\?\\usb#vid_9999#saved",
        device_name: "Saved Capture",
        width: 1280,
        height: 720,
        fps: 30,
      },
      ptz: { protocol: "visca_ip_raw_tcp" as const, host: "10.0.0.50", port: 5678 },
      ndi_output: { enabled: true, stream_name: "StageLock - USB", include_color_adjustments: true },
      framing: {
        auto_track_enabled: true,
        preset: "waist_up" as const,
        rule_of_thirds: "center" as const,
        auto_focus_enabled: true,
        focus_strategy: "one_push_af" as const,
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
      presets: [{ slot: 1, name: "Wide" }],
    };

    const { container } = render(
      <React.StrictMode>
        <AddCameraModal initialCamera={existing} onClose={onClose} onSave={onSave} onDelete={onDelete} />
      </React.StrictMode>
    );

    // Wait for USB scan to complete and verify existing camera name & PTZ were NOT clobbered (even under StrictMode!)
    await waitFor(() => expect(screen.getByText(/Cyt-FX4/)).toBeInTheDocument());
    expect(screen.getByDisplayValue("Stage USB Cam")).toBeInTheDocument();
    expect(screen.getByDisplayValue("10.0.0.50")).toBeInTheDocument();
    expect(screen.getByDisplayValue("5678")).toBeInTheDocument();
    expect(screen.getByText(/Saved Capture \(Saved\)/)).toBeInTheDocument();

    // Stray click on backdrop MUST NOT close the camera wizard while editing!
    fireEvent.click(container.querySelector(".modal-backdrop") as HTMLElement);
    expect(onClose).not.toHaveBeenCalled();

    // First save fails -> displays alert and stays open
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("HTTP 500: DB locked"));
    expect(onClose).not.toHaveBeenCalled();

    // Switch to discovered Cyt-FX4, change USB resolution & FPS, and save succeeds preserving id & framing
    const selects = screen.getAllByRole("combobox");
    fireEvent.change(selects[1], { target: { value: "\\\\?\\usb#vid_04b4#global" } });
    fireEvent.change(selects[2], { target: { value: "1280x720" } });
    fireEvent.change(screen.getByDisplayValue("30"), { target: { value: "60" } });
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() => expect(onSave).toHaveBeenCalledTimes(2));
    expect(onSave.mock.calls[1][1]).toBe(true);
    expect(onSave.mock.calls[1][0].id).toBe("cam-usb-1");
    expect(onSave.mock.calls[1][0].source).toMatchObject({
      kind: "usb",
      device_id: "\\\\?\\usb#vid_04b4#global",
      width: 1280,
      height: 720,
      fps: 60,
    });

    // Two-click delete inside Edit Camera modal (first failure displays alert, second succeeds)
    fireEvent.click(screen.getByRole("button", { name: "Remove Camera" }));
    expect(onDelete).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Confirm Remove Camera" }));
    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("HTTP 500: Remove failed"));
    fireEvent.click(screen.getByRole("button", { name: "Confirm Remove Camera" }));
    await waitFor(() => expect(onDelete).toHaveBeenCalledTimes(2));
    expect(onDelete).toHaveBeenLastCalledWith(existing);

    // Escape key closes cleanly
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalled();
  });

  it("pre-fills ONVIF and Canon XC camera settings in Edit mode", async () => {
    vi.spyOn(api, "discoverOnvif").mockResolvedValue({ devices: [] });
    const onvifCam = {
      id: "cam-onvif-1",
      name: "Sanctuary PTZ",
      enabled: true,
      source: {
        kind: "onvif" as const,
        host: "10.0.1.20",
        port: 8080,
        username: "op",
        password: "pw",
        resolved_rtsp_url: "rtsp://10.0.1.20:554/h264",
      },
      ptz: {
        protocol: "onvif" as const,
        host: "10.0.1.20",
        port: 8080,
        username: "op",
        password: "pw",
        profile_token: "Prof1",
      },
      ndi_output: { enabled: false, stream_name: "StageLock - Sanctuary", include_color_adjustments: true },
      framing: {
        auto_track_enabled: false,
        preset: "waist_up" as const,
        rule_of_thirds: "center" as const,
        auto_focus_enabled: true,
        focus_strategy: "one_push_af" as const,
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
      presets: [],
    };
    const { rerender } = render(<AddCameraModal initialCamera={onvifCam} onClose={vi.fn()} onSave={vi.fn()} />);
    await waitFor(() => expect(screen.getByDisplayValue("Sanctuary PTZ")).toBeInTheDocument());
    expect(screen.getAllByDisplayValue("10.0.1.20").length).toBeGreaterThan(0);

    // Also cover Canon XC PTZ initialization branch
    rerender(
      <AddCameraModal
        key="canon"
        initialCamera={{
          ...onvifCam,
          id: "cam-canon",
          source: { kind: "rtsp", url: "rtsp://10.0.1.30/live", latency_ms: 80, prefer_tcp: true },
          ptz: { protocol: "canon_xc", host: "10.0.1.30", port: 80, username: "canon", password: "xc" },
        }}
        onClose={vi.fn()}
        onSave={vi.fn()}
      />
    );
    expect(screen.getByDisplayValue("rtsp://10.0.1.30/live")).toBeInTheDocument();
  });

  it("preserves USB + VISCA over IP (UDP) settings under React.StrictMode and saves edited IP/port cleanly", async () => {
    vi.spyOn(api, "discoverUsb").mockResolvedValue({
      devices: [
        {
          device_id: "\\\\?\\usb#vid_04b4&pid_00f9#global",
          name: "Cyt-FX4",
          api: "mediafoundation",
          max_width: 1920,
          max_height: 1080,
        },
      ],
    });
    const onSave = vi.fn().mockResolvedValue(undefined);
    const usbViscaCam = {
      id: "cam-cyt-fx4",
      name: "Cyt-FX4",
      enabled: true,
      source: {
        kind: "usb" as const,
        device_id: "\\\\?\\usb#vid_04b4&pid_00f9#global",
        device_name: "Cyt-FX4",
        width: 1920,
        height: 1080,
        fps: 30,
      },
      ptz: { protocol: "visca_ip_raw_udp" as const, host: "10.7.21.7", port: 1259 },
      ndi_output: { enabled: false, stream_name: "StageLock - Cyt-FX4", include_color_adjustments: true },
      framing: {
        auto_track_enabled: true,
        preset: "close_up" as const,
        rule_of_thirds: "center" as const,
        auto_focus_enabled: true,
        focus_strategy: "one_push_af" as const,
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
      presets: [],
    };

    render(
      <React.StrictMode>
        <AddCameraModal initialCamera={usbViscaCam} onClose={vi.fn()} onSave={onSave} />
      </React.StrictMode>
    );

    await waitFor(() => expect(screen.getByDisplayValue("10.7.21.7")).toBeInTheDocument());
    expect(screen.getByDisplayValue("1259")).toBeInTheDocument();

    // Update IP and port with whitespace / editing and switch to Sony UDP header mode
    fireEvent.change(screen.getByDisplayValue("10.7.21.7"), { target: { value: " 10.7.21.9 " } });
    fireEvent.change(screen.getByDisplayValue("1259"), { target: { value: "52381" } });
    const selects = screen.getAllByRole("combobox");
    fireEvent.change(selects[selects.length - 1], { target: { value: "visca_ip_sony" } });
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));

    await waitFor(() => expect(onSave).toHaveBeenCalledTimes(1));
    expect(onSave.mock.calls[0][0].ptz).toEqual({
      protocol: "visca_ip_sony",
      host: "10.7.21.9",
      port: 52381,
    });
  });
});
