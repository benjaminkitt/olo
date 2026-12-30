#pragma once

#include "include/cef_frame.h"
#include <nlohmann/json.hpp>
#include <string>
#include <vector>

class Spelling {
public:
    bool spellingMessage(CefRefPtr<CefFrame>, CefRefPtr<CefListValue>);
    bool spellingReply(const nlohmann::json&);
    bool spellingMenu(CefRefPtr<CefFrame>, nlohmann::json&);
    void replaceSpelling(const std::string&);

private:
    CefRefPtr<CefFrame> spellingFrame();
    void showMenu(uint64_t ticket);

    CefString frameId_;
    uint64_t document_ = 0;
    int revision_ = 0;
    uint64_t checking_ = 0;
    bool errors_ = false;
    uint64_t guessing_ = 0;
    nlohmann::json menu_;
    std::vector<std::string> suggestions_;
};
