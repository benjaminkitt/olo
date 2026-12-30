#pragma once

#include "include/cef_request.h"
#include "include/cef_registration.h"
#include <functional>
#include <nlohmann/json.hpp>
#include <string>

class Accounts {
public:
    Accounts();
    ~Accounts();
    void startAccounts(const nlohmann::json&);
    void accountNavigation(CefRefPtr<CefRequest>, bool redirect);
    void accountCommit(const std::string& url, bool success);
    bool accountCommand(const std::string&, const nlohmann::json&);
    uint64_t passkeyFieldTicket() const;
    void validatePasskeyField(uint64_t ticket, std::function<void(bool)> done);
    void closeAccounts();

private:
    class Connection;
    CefRefPtr<Connection> accounts_;
    CefRefPtr<CefRegistration> accountObserver_;
};
