#pragma once

#include "include/cef_dialog_handler.h"
#include <nlohmann/json.hpp>
#include <span>

class Uploads : public CefDialogHandler {
public:
    static constexpr size_t limit = 128; // olo_browser_engine::MAX_UPLOADS
    Uploads();
    ~Uploads() override;
    bool OnFileDialog(CefRefPtr<CefBrowser>, FileDialogMode, const CefString&, const CefString&, const std::vector<CefString>&,
        const std::vector<CefString>&, const std::vector<CefString>&, CefRefPtr<CefFileDialogCallback>) override;
    void selectedFiles(const nlohmann::json&, std::span<const int>);
    void cancelPicker();
    void clearUploads();

private:
    struct Batch;
    bool currentPicker();
    void prepare(CefRefPtr<Batch>);
    void prepared(CefRefPtr<Batch>, bool);

    CefRefPtr<CefFileDialogCallback> picker_;
    uint64_t request_ = 0;
    uint64_t document_ = 0;
    CefString frame_;
    CefString url_;
    bool multiple_ = false;
    CefRefPtr<Batch> preparing_;
    std::vector<CefRefPtr<Batch>> shared_;
};
