#pragma once
#include <memory>
#include <string>
#include <vector>

namespace cas {
class Daemon;
struct BranchContext;

// Addresses remain fixed from dispatcher startup until all callbacks drain.
struct BranchMount {
    Daemon* daemon;
    std::shared_ptr<BranchContext> branch;
    std::string path;
};

struct MountPlan {
    std::vector<BranchMount> volumes;
    bool prepare(Daemon& daemon, const std::string& main_path,
                 const std::vector<std::string>& specs, std::string& error);
};

// One owner per CAS, including legacy single-volume daemons.
class StoreLease {
public:
    StoreLease() = default;
    StoreLease(const StoreLease&) = delete;
    StoreLease& operator=(const StoreLease&) = delete;
    ~StoreLease();
    bool acquire(const std::string& root);
private:
#ifdef _WIN32
    void* handle_ = nullptr;
#else
    int fd_ = -1;
#endif
};
}
