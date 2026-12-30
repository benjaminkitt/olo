#include "Browser.h"
#include "include/base/cef_bind.h"
#include "include/wrapper/cef_closure_task.h"
#include <algorithm>

namespace {

// Olo's spelling worker answers the profile. CEF dispatches these replies
// on the UI thread, where all tabs share one request sequence.
uint64_t sequence = 0;

void tell(CefRefPtr<CefFrame> frame, int revision, const char* action, const std::string& text, uint64_t ticket = 0)
{
    auto message = CefProcessMessage::Create("Olo.Spelling");
    auto args = message->GetArgumentList();
    args->SetInt(0, revision);
    args->SetString(1, action);
    args->SetString(2, text);
    args->SetDouble(3, double(ticket));
    frame->SendProcessMessage(PID_RENDERER, message);
}

}

CefRefPtr<CefFrame> Spelling::spellingFrame()
{
    auto* page = static_cast<Page*>(this);
    if (!page->browser || page->closing || !page->visible || page->sensitive || !page->editing
        || !revision_ || page->serial() != document_)
        return nullptr;
    auto frame = page->browser->GetFocusedFrame();
    if (!frame || !frame->IsValid() || frame->GetIdentifier() != frameId_)
        return nullptr;
    return frame;
}

bool Spelling::spellingMessage(CefRefPtr<CefFrame> frame, CefRefPtr<CefListValue> args)
{
    auto* page = static_cast<Page*>(this);
    const auto& options = page->owner.options;
    if (!options.spelling || options.private_session || !page->visible || !page->editing || page->sensitive
        || !frame->IsFocused() || args->GetSize() < 2)
        return true;
    int revision = args->GetInt(0);
    auto value = args->GetString(1);
    if (args->GetSize() == 2 && revision > 0 && !value.empty() && value.length() <= 8192) {
        if (guessing_)
            showMenu(guessing_);
        frameId_ = frame->GetIdentifier();
        document_ = page->serial();
        revision_ = revision;
        errors_ = false;
        checking_ = ++sequence;
        suggestions_.clear();
        page->send("spell_checker_check", { { "request_id", checking_ }, { "text", value.ToString() } });
    } else if (args->GetSize() == 3 && guessing_ && args->GetDouble(2) == double(guessing_)) {
        if (!spellingFrame() || revision != revision_ || value.empty() || value.length() > 128) {
            showMenu(guessing_);
            return true;
        }
        auto word = value.ToString();
        if (word.size() <= 128)
            page->send("spell_checker_guesses", { { "request_id", guessing_ }, { "word", std::move(word) } });
        else
            showMenu(guessing_);
    }
    return true;
}

bool Spelling::spellingReply(const Json& cmd)
{
    auto ticket = cmd.at("ticket").get<uint64_t>();
    if (!ticket)
        return false;
    if (ticket == checking_ && cmd.at("type") == "checked") {
        checking_ = 0;
        if (auto frame = spellingFrame()) {
            const auto& errors = cmd.at("errors");
            errors_ = !errors.empty();
            if (errors_)
                tell(frame, revision_, "errors", errors.dump());
        }
        return true;
    }
    if (ticket != guessing_ || cmd.at("type") != "guessed")
        return false;
    if (spellingFrame()) {
        for (const auto& item : cmd.at("guesses")) {
            const auto& guess = item.get_ref<const std::string&>();
            if (!guess.empty() && guess.size() <= 256)
                suggestions_.push_back(guess);
            if (suggestions_.size() == 8)
                break;
        }
    }
    showMenu(ticket);
    return true;
}

bool Spelling::spellingMenu(CefRefPtr<CefFrame> frame, Json& data)
{
    guessing_ = 0;
    suggestions_.clear();
    menu_ = nullptr;
    if (!errors_ || !data.value("editable", false) || !frame || frame->GetIdentifier() != frameId_ || !spellingFrame())
        return false;
    // Let the regular edit menu open even if a page stops responding.
    auto ticket = ++sequence;
    if (!CefPostDelayedTask(TID_UI, base::BindOnce([](CefRefPtr<Page> page, uint64_t ticket) {
            page->showMenu(ticket);
        }, CefRefPtr<Page>(static_cast<Page*>(this)), ticket), 350))
        return false;
    menu_ = std::move(data);
    guessing_ = ticket;
    tell(frame, revision_, "word", {}, ticket);
    return true;
}

void Spelling::showMenu(uint64_t ticket)
{
    if (ticket != guessing_)
        return;
    guessing_ = 0;
    auto* page = static_cast<Page*>(this);
    if (page->closing || !page->visible || document_ != page->serial())
        return;
    if (spellingFrame() && !suggestions_.empty())
        menu_["guesses"] = suggestions_;
    page->send("context", std::move(menu_));
}

void Spelling::replaceSpelling(const std::string& guess)
{
    if (std::find(suggestions_.begin(), suggestions_.end(), guess) == suggestions_.end())
        return;
    suggestions_.clear();
    if (auto frame = spellingFrame())
        tell(frame, revision_, "replace", guess);
}
