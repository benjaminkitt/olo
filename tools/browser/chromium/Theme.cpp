#include "Browser.h"
#include "include/base/cef_bind.h"
#include "include/cef_devtools_message_observer.h"
#include "include/cef_parser.h"
#include "include/wrapper/cef_closure_task.h"
#include <climits>
#include <string_view>
#include <utility>

namespace {

// In an isolated world, inspect the author's computed backgrounds before
// Blink's automatic darkening. A dark site may switch palettes in a media
// query or script without ever declaring color-scheme. Keep its light
// callouts and brand colours intact. Only the mode leaves this world.
constexpr char inspectPage[] = R"JS((() => {
    globalThis.oloPalette?.stop();
    const root = document.documentElement;
    if (!root || !document.body)
        return null;
    if (!/^(text\/html|application\/xhtml\+xml)$/.test(document.contentType))
        return 0;

    let swatch;
    function shade(color) {
        const rgb = color.match(/^rgba?\((\d+), (\d+), (\d+)(?:, ([\d.]+))?\)$/);
        if (rgb) {
            if (rgb[4] !== undefined && +rgb[4] < .85) return;
            return .2126 * rgb[1] + .7152 * rgb[2] + .0722 * rgb[3] < 128;
        }
        // Blink preserves newer CSS colours such as oklch() and color().
        // Ask it to convert this solid colour to sRGB, off the page.
        swatch ??= new OffscreenCanvas(1, 1).getContext('2d', {willReadFrequently:true});
        if (!swatch) return;
        swatch.clearRect(0, 0, 1, 1);
        swatch.fillStyle = color;
        swatch.fillRect(0, 0, 1, 1);
        const [r, g, b, a] = swatch.getImageData(0, 0, 1, 1).data;
        if (a >= 217) return .2126 * r + .7152 * g + .0722 * b < 128;
    }

    function needsDarkening() {
        const scheme = getComputedStyle(root).colorScheme;
        if (scheme.split(/\s+/).includes('only'))
            return false;
        const shades = new Map();
        function background(element) {
            if (!shades.has(element))
                shades.set(element, shade(getComputedStyle(element).backgroundColor));
            return shades.get(element);
        }
        // A short body's background can propagate to the entire canvas.
        const canvas = background(root) ?? background(document.body) ?? scheme.includes('dark');
        function surface(node) {
            for (let i = 0; node && i < 16; ++i, node = node.parentElement) {
                const value = background(node);
                if (value !== undefined) return value;
            }
            return canvas;
        }
        let dark = 0;
        for (const x of [.2, .5, .8]) {
            for (const y of [.2, .5, .8]) {
                if (surface(document.elementFromPoint(innerWidth * x, innerHeight * y))) ++dark;
            }
        }
        // A full-width light panel can occupy a third of an otherwise
        // dark viewport. An isolated bright callout should keep its colour.
        if (dark < 7) return true;
        const article = document.querySelector('main, [role="main"], article');
        if (!article) return false;
        const bounds = article.getBoundingClientRect();
        return bounds.top > innerHeight / 2 && bounds.width > innerWidth / 2
            && bounds.height > innerHeight / 2 && !surface(article);
    }

)JS"
#include "Contrast.inc"
R"JS(
    // A page can offer both schemes and still paint light paper. Blink
    // skips automatic darkening while the root's used scheme is dark.
    // Hold its light scheme only until the author paints a dark design.
    let schemeEffect;
    function mode() {
        schemeEffect?.cancel();
        schemeEffect = null;
        if (!needsDarkening()) return 0;
        if (!getComputedStyle(root).colorScheme.split(/\s+/).includes('dark')) return 1;
        const light = {colorScheme:'light'};
        schemeEffect = new Animation(new KeyframeEffect(root, [light, light], {fill:'both'}), null);
        schemeEffect.currentTime = 0;
        return getComputedStyle(root).colorScheme === 'light' ? 2 : 1;
    }
    let value = mode();
    contrast(value);
    let changed, frame;
    const events = new AbortController();
    function recheck() {
        if (frame || document.hidden) return;
        frame = requestAnimationFrame(() => {
            frame = 0;
            const next = mode();
            contrast(next);
            if (next === value) return;
            value = next;
            changed?.(value);
            changed = null;
        });
    }
    // React to a site's own theme switch without polling or observing
    // every change in its document. Coalesce a batch into one style read.
    const observer = new MutationObserver(recheck);
    const options = {attributeFilter: ['class', 'style', 'data-theme', 'data-color-mode', 'data-bs-theme']};
    observer.observe(root, options);
    observer.observe(document.body, options);
    const signal = events.signal;
    document.addEventListener('visibilitychange', recheck, {signal});
    addEventListener('pageshow', recheck, {signal});
    addEventListener('resize', recheck, {signal});
    addEventListener('scrollend', recheck, {signal});
    addEventListener('load', e => {
        if (e.target === document || e.target instanceof HTMLLinkElement) recheck();
    }, {signal, capture:true});
    addEventListener('transitionend', e => {
        if (e.propertyName === 'background-color' && (e.target === root || e.target === document.body)) recheck();
    }, {signal});
    globalThis.oloPalette = {
        next(previous) {
            if (previous !== value) return value;
            return new Promise(resolve => { changed = resolve; });
        },
        stop() {
            observer.disconnect();
            schemeEffect?.cancel();
            contrast(null);
            events.abort();
            cancelAnimationFrame(frame);
            changed?.(null);
            delete globalThis.oloPalette;
        }
    };
    return value;
})())JS";

// Blink keeps emulation state separately in each renderer. Olo's site
// exception comes from the top-level address, while a frame judges its
// own colours in an isolated world. No frame reads another document.
class Renderer {
public:
    Renderer(Page& page, std::string session = {}, std::string parent = {})
        : parent(std::move(parent))
        , page_(page)
        , session_(std::move(session))
    {
    }

    const std::string parent;

    void followFrames()
    {
        auto filter = CefListValue::Create();
        auto iframe = CefDictionaryValue::Create();
        iframe->SetString("type", "iframe");
        filter->SetDictionary(0, iframe);
        auto rest = CefDictionaryValue::Create();
        rest->SetBool("exclude", true);
        filter->SetDictionary(1, rest);
        auto params = CefDictionaryValue::Create();
        params->SetBool("autoAttach", true);
        params->SetBool("waitForDebuggerOnStart", false);
        params->SetBool("flatten", true);
        params->SetList("filter", filter);
        send("Target.setAutoAttach", params);
        if (!session_.empty())
            send("Page.enable", nullptr);
    }

    void update(bool enabled, bool navigation)
    {
        // Undo the page's light ink and logo effects while the dark paper
        // is still present. A new media query can repaint it immediately.
        if (context_ && !navigation && !enabled && enabled_)
            evaluate("globalThis.oloPalette?.stop()", false);
        auto media = CefDictionaryValue::Create();
        auto features = CefListValue::Create();
        auto scheme = CefDictionaryValue::Create();
        scheme->SetString("name", "prefers-color-scheme");
        scheme->SetString("value", page_.owner.dark ? "dark" : "light");
        features->SetDictionary(0, scheme);
        media->SetList("features", features);
        media_ = send("Emulation.setEmulatedMedia", media);
        if (!navigation && enabled == enabled_)
            return;
        // On a live switch, prepare the page's palette and button labels
        // before Blink changes the ink. New pages need the filter at once,
        // before the parser can produce their first frame.
        deferred_ = enabled && !navigation;
        if (!deferred_)
            autoDark(enabled);
        // Discard replies sent for an earlier document or preference.
        command_ = 0;
        context_ = 0;
        enabled_ = enabled;
        inspect();
    }

    void fallback()
    {
        if (std::exchange(deferred_, false))
            autoDark(true);
    }

    void inspect()
    {
        if (enabled_ && !page_.closing)
            issue(Step::Frame, "Page.getFrameTree", nullptr);
    }

    bool waiting(int id) const { return id && id == command_; }
    int media() const { return media_; }
    int context() const { return context_; }
    bool deferred() const { return deferred_; }

    int afterPaint(int context)
    {
        if (context <= 0)
            return 0;
        // The first callback precedes paint. The next follows it. Use
        // the isolated world so the site cannot intercept either one.
        auto params = CefDictionaryValue::Create();
        params->SetInt("contextId", context);
        params->SetString("expression", "new Promise(done => requestAnimationFrame(() => requestAnimationFrame(() => done(true))))");
        params->SetBool("awaitPromise", true);
        params->SetBool("silent", true);
        return send("Runtime.evaluate", params);
    }

    void reply(CefRefPtr<CefDictionaryValue> data)
    {
        command_ = 0;
        if (!enabled_ || !data || data->HasKey("exceptionDetails"))
            return fallback();
        if (step_ == Step::Frame) {
            auto tree = data->GetDictionary("frameTree");
            auto frame = tree ? tree->GetDictionary("frame") : nullptr;
            if (!frame || frame->GetString("id").empty())
                return fallback();
            auto params = CefDictionaryValue::Create();
            params->SetString("frameId", frame->GetString("id"));
            params->SetString("worldName", "Olo page colours");
            return issue(Step::World, "Page.createIsolatedWorld", params);
        }
        if (step_ == Step::World) {
            context_ = data->GetInt("executionContextId");
            if (context_ > 0)
                return evaluate(inspectPage, false);
            return fallback();
        }
        auto result = data->GetDictionary("result");
        if (!result || result->GetType("value") != VTYPE_INT)
            return fallback();
        int mode = result->GetInt("value");
        if (mode < 0 || mode > 2)
            return fallback();
        deferred_ = false;
        // Blink caches the scheme when enabling its filter. Refresh it
        // after a light canvas switched from a claimed dark scheme.
        if (mode == 2)
            autoDark(false);
        autoDark(mode != 0);
        // The renderer resolves this promise only on a change. No Runtime
        // event subscription is needed, even in a private window.
        auto next = "globalThis.oloPalette?.next(" + std::to_string(mode) + ")";
        evaluate(next.c_str(), true);
    }

private:
    enum class Step { Frame, World, Read };

    int send(const char* method, CefRefPtr<CefDictionaryValue> params)
    {
        auto host = page_.browser->GetHost();
        if (session_.empty())
            return host->ExecuteDevToolsMethod(0, method, params);
        // Only the raw CEF API accepts a session ID. Keep child requests
        // distinct from the positive IDs CEF assigns to the main page.
        sequence_ = sequence_ == INT_MIN ? -1 : sequence_ - 1;
        auto packet = CefDictionaryValue::Create();
        packet->SetInt("id", sequence_);
        packet->SetString("sessionId", session_);
        packet->SetString("method", method);
        if (params)
            packet->SetDictionary("params", params);
        auto message = CefValue::Create();
        message->SetDictionary(packet);
        auto text = CefWriteJSON(message, JSON_WRITER_DEFAULT).ToString();
        return host->SendDevToolsMessage(text.data(), text.size()) ? sequence_ : 0;
    }

    void autoDark(bool enabled)
    {
        auto mode = CefDictionaryValue::Create();
        mode->SetBool("enabled", enabled);
        send("Emulation.setAutoDarkModeOverride", mode);
    }

    void issue(Step step, const char* method, CefRefPtr<CefDictionaryValue> params)
    {
        step_ = step;
        command_ = send(method, params);
        if (!command_)
            fallback();
    }

    void evaluate(const char* expression, bool wait)
    {
        auto params = CefDictionaryValue::Create();
        params->SetInt("contextId", context_);
        params->SetString("expression", expression);
        params->SetBool("returnByValue", true);
        params->SetBool("silent", true);
        params->SetBool("awaitPromise", wait);
        issue(Step::Read, "Runtime.evaluate", params);
    }

    Page& page_;
    const std::string session_;
    Step step_ = Step::Frame;
    int command_ = 0;
    int media_ = 0;
    int context_ = 0;
    int sequence_ = 0;
    bool enabled_ = false;
    bool deferred_ = false;
};

}

class Theme::Palette final : public CefDevToolsMessageObserver {
    enum class Hold { None, Renderer, View, Drain };

public:
    explicit Palette(Page& page)
        : page_(page)
        , main_(page)
    {
    }

    void update(bool enabled, bool navigation)
    {
        bool switching = enabled != enabled_ && !navigation;
        if (switching || navigation) {
            ++change_;
            paint_ = 0;
            hold_ = switching && page_.visible ? Hold::Renderer : Hold::None;
        }
        int context = main_.context();
        enabled_ = enabled;
        main_.update(enabled, navigation);
        // Follow frames before the first navigation, including in light
        // mode. A later switch must reach frames that have already loaded.
        if (!attached_) {
            attached_ = true;
            main_.followFrames();
        }
        for (auto& [_, frame] : frames_)
            frame.update(enabled, false);
        // A renderer that has stopped responding or drawing cannot hold
        // the previous frame past this deadline.
        if (switching && (enabled || hold_ != Hold::None)) {
            if (!CefPostDelayedTask(TID_UI, base::BindOnce(&Palette::expire, this, change_), 250))
                expire(change_);
            else if (hold_ == Hold::Renderer && !enabled)
                waitForPaint(context);
        }
    }

    void inspect() { main_.inspect(); }

    bool holdPaint()
    {
        // Blink can confirm the new styles while the compositor still
        // has old tiles in flight. Drop its first view and give it one
        // frame interval to finish rasterizing before asking for a copy.
        if (hold_ == Hold::View) {
            hold_ = Hold::Drain;
            int fps = page_.browser->GetHost()->GetWindowlessFrameRate();
            int interval = fps > 0 ? (1000 + fps - 1) / fps : 17;
            if (!CefPostDelayedTask(TID_UI, base::BindOnce(&Palette::drained, this, change_), interval))
                resumePaint();
        }
        return hold_ != Hold::None;
    }

    void cancelPaint()
    {
        paint_ = 0;
        hold_ = Hold::None;
    }

    void close()
    {
        ++change_;
        cancelPaint();
        firstLoad.Reset();
    }

    // A very fast local response can arrive before the renderer has
    // applied prefers-color-scheme. Wait asynchronously for its first
    // reply, with a fallback if the DevTools session is interrupted.
    void start(base::OnceClosure load)
    {
        firstLoad = std::move(load);
        if (!main_.media() || !CefPostDelayedTask(TID_UI, base::BindOnce(&Palette::ready, this), 100))
            ready();
    }

    void cancel() { firstLoad.Reset(); }

    void OnDevToolsMethodResult(CefRefPtr<CefBrowser>, int id, bool success, const void* bytes, size_t size) override
    {
        if (firstLoad && id == main_.media())
            return ready();
        if (paint_ && id == paint_)
            return requestView();
        if (!main_.waiting(id) || page_.closing)
            return;
        auto value = success && bytes && size && size <= (1 << 20) ? CefParseJSON(bytes, size, JSON_PARSER_RFC) : nullptr;
        main_.reply(value ? value->GetDictionary() : nullptr);
        if (hold_ == Hold::Renderer && enabled_ && !paint_ && !main_.deferred())
            waitForPaint(main_.context());
    }

    bool OnDevToolsMessage(CefRefPtr<CefBrowser>, const void* bytes, size_t size) override
    {
        if (!attached_ || page_.closing || !bytes || !size || size > (1 << 20))
            return false;
        // CEF's decoded events and results omit the enclosing session ID.
        std::string_view wire(static_cast<const char*>(bytes), size);
        if (wire.find("\"sessionId\"") == std::string_view::npos)
            return false;
        auto value = CefParseJSON(bytes, size, JSON_PARSER_RFC);
        auto data = value ? value->GetDictionary() : nullptr;
        if (!data)
            return false;
        auto session = data->GetString("sessionId").ToString();
        auto parent = frames_.find(session);
        if (!session.empty() && parent == frames_.end())
            return false;
        auto method = data->GetString("method");
        auto params = data->GetDictionary("params");
        if (params && method == "Target.attachedToTarget") {
            auto info = params->GetDictionary("targetInfo");
            auto child = params->GetString("sessionId").ToString();
            if (info && info->GetString("type") == "iframe" && !child.empty() && frames_.size() < 128) {
                auto [it, added] = frames_.try_emplace(child, page_, child, session);
                if (added) {
                    it->second.update(enabled_, true);
                    it->second.followFrames();
                }
            }
        } else if (params && method == "Target.detachedFromTarget") {
            detach(params->GetString("sessionId").ToString());
        } else if (parent != frames_.end()) {
            auto& frame = parent->second;
            if (frame.waiting(data->GetInt("id")))
                frame.reply(data->GetDictionary("result"));
            else if (method == "Page.frameNavigated")
                frame.update(enabled_, true);
            else if (method == "Page.loadEventFired")
                frame.inspect();
        }
        return !session.empty();
    }

    void OnDevToolsAgentDetached(CefRefPtr<CefBrowser>) override
    {
        attached_ = false;
        frames_.clear();
        resumePaint();
    }

private:
    void ready()
    {
        if (firstLoad && !page_.closing)
            std::move(firstLoad).Run();
    }

    void waitForPaint(int context)
    {
        paint_ = main_.afterPaint(context);
        if (!paint_)
            requestView();
    }

    void requestView()
    {
        paint_ = 0;
        hold_ = Hold::View;
        if (!page_.closing && page_.visible)
            page_.browser->GetHost()->Invalidate(PET_VIEW);
    }

    void drained(uint64_t change)
    {
        if (change == change_ && hold_ == Hold::Drain)
            resumePaint();
    }

    void resumePaint()
    {
        if (hold_ == Hold::None)
            return;
        cancelPaint();
        if (!page_.closing && page_.visible)
            page_.browser->GetHost()->Invalidate(PET_VIEW);
    }

    void expire(uint64_t change)
    {
        // A posted task can outlive its page. close() invalidates it.
        if (change != change_ || page_.closing)
            return;
        main_.fallback();
        for (auto& [_, frame] : frames_)
            frame.fallback();
        resumePaint();
    }

    void detach(const std::string& id)
    {
        if (!frames_.erase(id))
            return;
        for (auto it = frames_.begin(); it != frames_.end();) {
            if (it->second.parent != id) {
                ++it;
                continue;
            }
            auto child = it->first;
            detach(child);
            it = frames_.begin();
        }
    }

    Page& page_;
    Renderer main_;
    base::OnceClosure firstLoad;
    std::map<std::string, Renderer> frames_;
    uint64_t change_ = 0;
    int paint_ = 0;
    Hold hold_ = Hold::None;
    bool attached_ = false;
    bool enabled_ = false;
    IMPLEMENT_REFCOUNTING(Palette);
};

Theme::Theme() = default;
Theme::~Theme() = default;

void Theme::theme(bool navigation)
{
    auto& page = *static_cast<Page*>(this);
    if (page.closing || !page.browser)
        return;
    if (!palette_) {
        navigation = true;
        palette_ = new Palette(page);
        themeObserver_ = page.browser->GetHost()->AddDevToolsMessageObserver(palette_);
    }
    CefURLParts parts;
    auto frame = page.browser->GetMainFrame();
    bool enabled = page.owner.dark && page.owner.forceDark && frame && CefParseURL(frame->GetURL(), parts)
        && !page.owner.exceptions.contains(CefString(&parts.host).ToString());
    palette_->update(enabled, navigation);
}

void Theme::afterTheme(base::OnceClosure load)
{
    if (palette_ && themeObserver_ && static_cast<Page*>(this)->owner.dark)
        palette_->start(std::move(load));
    else
        std::move(load).Run();
}

void Theme::cancelFirstLoad()
{
    if (palette_)
        palette_->cancel();
}

bool Theme::holdThemePaint()
{
    return palette_ && palette_->holdPaint();
}

void Theme::cancelThemePaint()
{
    if (palette_)
        palette_->cancelPaint();
}

void Theme::refreshTheme()
{
    if (palette_)
        palette_->inspect();
}

void Theme::endTheme()
{
    if (palette_)
        palette_->close();
    themeObserver_ = nullptr;
    palette_ = nullptr;
}
