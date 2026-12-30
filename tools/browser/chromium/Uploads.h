#pragma once

#include "include/cef_dialog_handler.h"
#include "include/cef_frame_handler.h"
#include "include/cef_registration.h"
#include <memory>
#include <nlohmann/json.hpp>
#include <span>

class Uploads : public CefDialogHandler, public CefFrameHandler {
public:
    static constexpr size_t limit = 128; // olo_browser_engine::MAX_UPLOADS
    Uploads();
    ~Uploads() override;
    void pickerNavigation(CefRefPtr<CefFrame>);
    void OnFrameDetached(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>) override;
    void endUploads();
    bool OnFileDialog(CefRefPtr<CefBrowser>, FileDialogMode, const CefString&, const CefString&, const std::vector<CefString>&,
        const std::vector<CefString>&, const std::vector<CefString>&, CefRefPtr<CefFileDialogCallback>) override;
    void selectedFiles(const nlohmann::json&, std::span<const int>);
    void cancelPicker();
    void clearUploads();

private:
    struct Batch;
    struct Request;
    class Monitor;
    bool available();
    bool currentPicker();
    void prepare(CefRefPtr<Batch>);
    void prepared(CefRefPtr<Batch>, bool);
    void expireDrop(uint64_t);
    void finishPicker(bool delivered, bool detached = false);

    CefRefPtr<CefRegistration> observing_;
    std::unique_ptr<Request> picker_;
    CefRefPtr<Batch> preparing_;
    std::vector<CefRefPtr<Batch>> shared_;
};
