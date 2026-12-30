#include "Browser.h"
#include "include/cef_input_event_utils.h"
#include <algorithm>
#include <array>
#include <cmath>
#include <limits>
#include <linux/input-event-codes.h>
#include <string_view>
#include <utility>

namespace {

constexpr size_t clipboardLimit = 16000;

uint32_t modifiers(const Json& cmd)
{
    int keys = cmd.value("modifiers", 0);
    int buttons = cmd.value("buttons", 0);
    return (keys & 1 ? CEF_EVENTFLAG_ALT_DOWN : 0)
        | (keys & 2 ? CEF_EVENTFLAG_CONTROL_DOWN : 0)
        | (keys & 4 ? CEF_EVENTFLAG_SHIFT_DOWN : 0)
        | (keys & 8 ? CEF_EVENTFLAG_COMMAND_DOWN : 0)
        | (buttons & 1 ? CEF_EVENTFLAG_LEFT_MOUSE_BUTTON : 0)
        | (buttons & 2 ? CEF_EVENTFLAG_RIGHT_MOUSE_BUTTON : 0)
        | (buttons & 4 ? CEF_EVENTFLAG_MIDDLE_MOUSE_BUTTON : 0);
}

cef_mouse_button_type_t button(int bits)
{
    if (bits & 1)
        return CEF_MOUSE_BUTTON_LEFT;
    if (bits & 2)
        return CEF_MOUSE_BUTTON_RIGHT;
    if (bits & 4)
        return CEF_MOUSE_BUTTON_MIDDLE;
    return CEF_MOUSE_BUTTON_NONE;
}

void pointer(CefBrowserHost& host, const Json& cmd, double scale, int& wheelPhase)
{
    // Browser measures positions in device pixels and scroll distances in points.
    float x = cmd.value("x", 0.) / scale;
    float y = cmd.value("y", 0.) / scale;
    int kind = cmd.value("kind", -1);
    if (kind == 4) {
        host.SendCaptureLostEvent();
        return;
    }
    if (kind == 5) {
        CefWheelInputEvent event;
        event.x = event.screen_x = x;
        event.y = event.screen_y = y;
        event.modifiers = modifiers(cmd);
        event.delta_x = -cmd.value("dx", 0.f);
        event.delta_y = -cmd.value("dy", 0.f);
        event.wheel_ticks_x = -cmd.value("ticks_x", 0.f) / 120;
        event.wheel_ticks_y = -cmd.value("ticks_y", 0.f) / 120;
        event.delta_units = cmd.value("precise", false) ? CEF_GESTURE_SCROLL_PRECISE_PIXEL : CEF_GESTURE_SCROLL_PIXEL;
        // The kit ends the finger scroll before starting the glide.
        int phase = cmd.value("phase", 0);
        if (phase == 3) {
            if (!wheelPhase)
                return;
            (wheelPhase == 2 ? event.momentum_phase : event.phase) = CEF_WHEEL_PHASE_ENDED;
            wheelPhase = 0;
        } else if (phase == 1 || phase == 2) {
            (phase == 2 ? event.momentum_phase : event.phase) = wheelPhase == phase ? CEF_WHEEL_PHASE_CHANGED : CEF_WHEEL_PHASE_BEGAN;
            wheelPhase = phase;
        }
        host.SendWheelEvent(event);
        return;
    }
    if (kind < 0 || kind > 3)
        return;
    CefMouseInputEvent event;
    event.x = event.screen_x = x;
    event.y = event.screen_y = y;
    event.modifiers = modifiers(cmd);
    event.pointer_type = CEF_POINTER_TYPE_MOUSE;
    event.pointer_id = INT32_MAX;
    event.device_id = -1;
    event.pressure = std::numeric_limits<float>::quiet_NaN();
    if (kind < 2) {
        event.type = kind == 0 ? CEF_MOUSE_EVENT_DOWN : CEF_MOUSE_EVENT_UP;
        event.button = button(cmd.value("button", 0));
        event.click_count = std::clamp(cmd.value("count", 1), 1, 3);
    } else {
        event.type = kind == 2 ? CEF_MOUSE_EVENT_MOVE : CEF_MOUSE_EVENT_LEAVE;
        event.button = button(cmd.value("buttons", 0));
    }
    host.SendMouseEvent(event);
}

// Use Chromium's own evdev table for KeyboardEvent.code. The active layout
// determines KeyboardEvent.key independently, even on key release.
constexpr auto physicalKeys = [] {
    struct Key {
        unsigned evdev;
        uint32_t code;
    };
#define DOM_CODE_DECLARATION constexpr Key keys[] =
#define DOM_CODE(usb, evdev, xkb, win, mac, code, id) { evdev, CEF_DOM_CODE_##id }
#include "include/base/internal/cef_dom_code_data.inc"
#undef DOM_CODE
#undef DOM_CODE_DECLARATION
    std::array<uint32_t, KEY_CNT> result {};
    for (auto [evdev, code] : keys) {
        if (evdev)
            result[evdev] = code;
    }
    return result;
}();

uint32_t namedKey(std::string_view name)
{
    static constexpr std::pair<std::string_view, uint32_t> keys[] = {
        { "Left", CEF_DOM_KEY_ARROW_LEFT }, { "Right", CEF_DOM_KEY_ARROW_RIGHT },
        { "Up", CEF_DOM_KEY_ARROW_UP }, { "Down", CEF_DOM_KEY_ARROW_DOWN },
        { "Return", CEF_DOM_KEY_ENTER }, { "Menu", CEF_DOM_KEY_CONTEXT_MENU },
        { "LeftShift", CEF_DOM_KEY_SHIFT }, { "LeftControl", CEF_DOM_KEY_CONTROL },
        { "LeftAlt", CEF_DOM_KEY_ALT }, { "Caps_lock", CEF_DOM_KEY_CAPS_LOCK },
        { "Num_lock", CEF_DOM_KEY_NUM_LOCK }, { "Scroll_lock", CEF_DOM_KEY_SCROLL_LOCK },
#define DOM_KEY_MAP_DECLARATION_START
#define DOM_KEY_MAP(label, id, value) { label, CEF_DOM_KEY_##id },
#define DOM_KEY_UNI DOM_KEY_MAP
#define DOM_KEY_MAP_DECLARATION_END
#include "include/base/internal/cef_dom_key_data.inc"
#undef DOM_KEY_MAP_DECLARATION_END
#undef DOM_KEY_UNI
#undef DOM_KEY_MAP
#undef DOM_KEY_MAP_DECLARATION_START
    };
    for (const auto& [label, key] : keys) {
        if (label == name)
            return key;
    }
    return CEF_DOM_KEY_UNIDENTIFIED;
}

void key(CefBrowserHost& host, const Json& cmd)
{
    CefKeyboardInputEvent event;
    bool down = cmd.value("down", false);
    event.type = down ? CEF_KEY_EVENT_RAWKEYDOWN : CEF_KEY_EVENT_KEYUP;
    event.modifiers = modifiers(cmd);
    if (cmd.value("repeat", false))
        event.modifiers |= CEF_EVENTFLAG_IS_REPEAT;
    auto physical = cmd.find("physical");
    if (physical != cmd.end() && physical->is_number_unsigned()) {
        auto evdev = physical->get<unsigned>();
        if (evdev < physicalKeys.size())
            event.dom_code = physicalKeys[evdev];
    }
    if (event.dom_code >= CEF_DOM_CODE_CONTROL_LEFT && event.dom_code <= CEF_DOM_CODE_META_LEFT)
        event.modifiers |= CEF_EVENTFLAG_IS_LEFT;
    if (event.dom_code >= CEF_DOM_CODE_CONTROL_RIGHT && event.dom_code <= CEF_DOM_CODE_META_RIGHT)
        event.modifiers |= CEF_EVENTFLAG_IS_RIGHT;
    if (event.dom_code >= CEF_DOM_CODE_NUMPAD_DIVIDE && event.dom_code <= CEF_DOM_CODE_NUMPAD_DECIMAL)
        event.modifiers |= CEF_EVENTFLAG_IS_KEY_PAD;

    auto code = cmd.value("code", 0u);
    if (code > 0x10ffff || (code >= 0xd800 && code <= 0xdfff))
        return;
    event.dom_key = code ? CEF_DOM_KEY_UNICODE_FLAG | code : namedKey(cmd.value("key", ""));
    event.windows_key_code = CefWindowsKeyCodeFromDomCodeAndKey(event.dom_code, event.dom_key);
    if (code <= 0xffff) {
        event.text[0] = code;
    } else {
        event.text[0] = 0xd800 + ((code - 0x10000) >> 10);
        event.text[1] = 0xdc00 + (code & 1023);
    }
    std::copy_n(event.text, 4, event.unmodified_text);
    host.SendKeyboardEvent(event);
    // The kit suppresses insert during composition. Only the eventual IME
    // commit should insert those characters.
    if (down && cmd.value("insert", false) && (code == '\r' || (code >= ' ' && code != 127))) {
        event.type = CEF_KEY_EVENT_CHAR;
        event.windows_key_code = event.text[0];
        event.modifiers &= ~CEF_EVENTFLAG_IS_REPEAT;
        host.SendKeyboardEvent(event);
    }
}

}

bool Page::input(const std::string& type, const Json& cmd)
{
    if (!browser)
        return false;
    auto host = browser->GetHost();
    if (type == "pointer") {
        pointer(*host, cmd, scale(), wheelPhase);
    } else if (type == "key") {
        key(*host, cmd);
    } else if (type == "focus") {
        bool focused = cmd.value("focused", false);
        if (!focused) {
            pasteRequest = 0;
            wheelPhase = 0;
        }
        host->SetFocus(focused);
    } else if (type == "preedit") {
        CefString text(cmd.value("text", ""));
        if (text.empty()) {
            compositionRange = CefRange::InvalidRange();
            host->ImeCancelComposition();
        } else {
            uint32_t end = text.length();
            CefCompositionUnderline line;
            line.range = { 0, end };
            line.style = CEF_CUS_SOLID;
            host->ImeSetComposition(text, { line }, CefRange::InvalidRange(), CefRange(end, end));
        }
    } else if (type == "commit") {
        CefString text(cmd.value("text", ""));
        int start = cmd.value("start", 0);
        int length = cmd.value("length", 0);
        if (start || length) {
            // Olo measures a replacement from the start of the preedit or
            // the current cursor. Chromium takes absolute UTF-16 offsets.
            uint32_t cursor = compositionRange != CefRange::InvalidRange() ? compositionRange.from : selectionRange.to;
            int64_t first = int64_t(cursor) + start;
            if (!editing || sensitive || owner.options.private_session || surrounding.is_null() || cursor == UINT32_MAX
                || first < 0 || length < 0 || first + length >= UINT32_MAX) {
                send("view_release_input", { { "input_id", cmd.at("request") } });
                return true;
            }
            // ImeCommitText with a replacement preserves the old selection.
            // A shorter edit would leave the next preedit inside the suffix.
            uint32_t end = text.length();
            host->ImeSetComposition(text, {}, CefRange(first, first + length), CefRange(end, end));
            host->ImeFinishComposingText(false);
        } else {
            host->ImeCommitText(text, CefRange::InvalidRange(), 0);
        }
        compositionRange = CefRange::InvalidRange();
    } else if (type == "paste") {
        if (editing) {
            pasteRequest = cmd.at("request").get<uint64_t>();
            send("view_read_clipboard", { { "answer_id", pasteRequest }, { "origin", "" } });
        }
    } else if (type == "clipboard") {
        if (pasteRequest && cmd.value("request", uint64_t(0)) == pasteRequest) {
            pasteRequest = 0;
            auto text = cmd.value("text", "");
            if (editing && !text.empty() && text.size() <= clipboardLimit)
                host->ImeCommitText(text, CefRange::InvalidRange(), 0);
        }
    } else if (type == "copy" || type == "cut") {
        if (!sensitive && !selection.empty()) {
            send("view_write_clipboard", { { "text", selection } });
            if (auto frame = browser->GetFocusedFrame(); frame && editing && type == "cut")
                frame->Delete();
        }
    } else if (type == "select_all" || type == "undo" || type == "redo") {
        if (auto frame = browser->GetFocusedFrame()) {
            if (type == "select_all")
                frame->SelectAll();
            else if (type == "undo")
                frame->Undo();
            else
                frame->Redo();
        }
    } else {
        return false;
    }
    if (type == "key" || type == "commit" || type == "preedit") {
        auto request = cmd.at("request").get<uint64_t>();
        auto frame = browser->GetFocusedFrame();
        if (!frame || !frame->IsValid() || inputRequests.size() >= 4096) {
            send("view_release_input", { { "input_id", request } });
        } else {
            inputRequests.insert(request);
            auto message = CefProcessMessage::Create("Olo.Input");
            auto args = message->GetArgumentList();
            args->SetInt(0, int(request >> 32));
            args->SetInt(1, int(request));
            frame->SendProcessMessage(PID_RENDERER, message);
        }
    }
    return true;
}

void Page::releaseInputs()
{
    // Navigation can replace the renderer before it acknowledges an edit.
    for (auto request : inputRequests)
        send("view_release_input", { { "input_id", request } });
    inputRequests.clear();
}

void Page::OnTextSelectionChanged(CefRefPtr<CefBrowser>, const CefString& text, const CefRange& range)
{
    selectionRange = range;
    selection.clear();
    // Cut must leave the selection intact if it wouldn't fit in the reply.
    if (sensitive || text.empty() || text.length() > clipboardLimit
        || text.length() != std::max(range.from, range.to) - std::min(range.from, range.to))
        return;
    auto selected = text.ToString();
    if (selected.size() <= clipboardLimit)
        selection = std::move(selected);
}

void Page::OnImeCompositionRangeChanged(CefRefPtr<CefBrowser>, const CefRange& range, const CefRenderHandler::RectList& bounds)
{
    compositionRange = range;
    if (!editing || bounds.empty())
        return;
    const auto& last = bounds.back();
    auto pixels = [this](double value) { return std::lround(value * scale()); };
    // The Wayland caret rectangle needs at least one whole point of width.
    caret = { pixels(double(last.x) + last.width), pixels(last.y), int(std::ceil(scale())), pixels(last.height) };
    state();
}

bool Page::OnProcessMessageReceived(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame> frame, CefProcessId source, CefRefPtr<CefProcessMessage> message)
{
    if (source != PID_RENDERER)
        return false;
    auto args = message->GetArgumentList();
    if (!browser || closing || !frame || !frame->IsValid() || !args)
        return true;
    if (message->GetName() == "Olo.Spelling")
        return spellingMessage(frame, args);
    if (message->GetName() == "Olo.Input") {
        if (args->GetSize() == 2) {
            auto request = (uint64_t(uint32_t(args->GetInt(0))) << 32) | uint32_t(args->GetInt(1));
            if (inputRequests.erase(request))
                send("view_release_input", { { "input_id", request } });
        }
        return true;
    }
    if (message->GetName() == "Olo.Text") {
        if (!editing || sensitive || owner.options.private_session || !frame->IsFocused())
            return true;
        if (!args->GetSize()) {
            sensitive = true;
            selection.clear();
            surrounding = nullptr;
            state();
            return true;
        }
        if (args->GetSize() != 5)
            return true;
        int cursor = args->GetInt(2);
        int anchor = args->GetInt(3);
        auto before = args->GetString(0);
        auto after = args->GetString(1);
        auto selected = args->GetString(4);
        if (cursor < 0 || anchor < 0 || before.length() > 1024 || after.length() > 1024 || selected.length() > clipboardLimit)
            return true;
        selectionRange = CefRange(anchor, cursor);
        selection.clear();
        if (selected.length() == size_t(std::abs(cursor - anchor))) {
            auto text = selected.ToString();
            if (text.size() <= clipboardLimit)
                selection = std::move(text);
        }
        Json context = { before.ToString(), after.ToString(), anchor - cursor };
        if (context != surrounding) {
            surrounding = std::move(context);
            state();
        }
        return true;
    }
    if (message->GetName() != "Olo.Focus" || args->GetSize() < 2)
        return false;
    editing = args->GetBool(0);
    sensitive = args->GetBool(1);
    pasteRequest = 0;
    selection.clear();
    surrounding = nullptr;
    selectionRange = compositionRange = CefRange::InvalidRange();
    caret = nullptr;
    // The renderer supplies element bounds in device pixels until Blink
    // reports the position of the text being composed.
    if (editing && args->GetSize() >= 6)
        caret = { args->GetInt(2), args->GetInt(3), int(std::ceil(scale())), args->GetInt(5) };
    state();
    return true;
}
