import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { ContextMenu } from "./ContextMenu";

describe("ContextMenu (program-specific right-click menu behavior)", () => {
  it("renders title, items, dividers, handles item click, disabled items, outside click, and Escape", () => {
    const onSelect = vi.fn();
    const onDisabled = vi.fn();
    const onClose = vi.fn();

    render(
      <div>
        <div data-testid="outside">Outside area</div>
        <ContextMenu
          x={5000}
          y={5000}
          title="Cam 1 · USB"
          onClose={onClose}
          items={[
            { id: "edit", label: "Edit Camera Settings…", shortcut: "E", onSelect },
            { id: "sep", divider: true },
            { id: "disabled", label: "Unavailable", disabled: true, onSelect: onDisabled },
            { id: "del", label: "Remove Camera", danger: true, onSelect: vi.fn() },
          ]}
        />
      </div>
    );

    expect(screen.getByRole("menu")).toBeInTheDocument();
    expect(screen.getByText("Cam 1 · USB")).toBeInTheDocument();
    expect(screen.getByRole("separator")).toBeInTheDocument();

    // Disabled item does not fire callback
    fireEvent.click(screen.getByRole("menuitem", { name: "Unavailable" }));
    expect(onDisabled).not.toHaveBeenCalled();

    // Enabled item fires onClose + onSelect
    fireEvent.click(screen.getByRole("menuitem", { name: /Edit Camera Settings/i }));
    expect(onSelect).toHaveBeenCalledTimes(1);
    expect(onClose).toHaveBeenCalledTimes(1);

    // Context-menu on the menu itself is suppressed
    const menuCtxEvent = new MouseEvent("contextmenu", { bubbles: true, cancelable: true });
    screen.getByRole("menu").dispatchEvent(menuCtxEvent);
    expect(menuCtxEvent.defaultPrevented).toBe(true);

    // Outside mousedown & Escape close cleanly
    fireEvent.mouseDown(screen.getByTestId("outside"));
    expect(onClose).toHaveBeenCalledTimes(2);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(3);
  });
});
