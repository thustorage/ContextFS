#pragma once
#include <string>

namespace cas {

// Returns the locale-independent ASCII-lowercase key used for branch identity,
// uniqueness, reservations, and reserved-name checks across all platforms.
std::string canonical_branch_name(const std::string& name);

bool is_valid_branch_name(const std::string& name);

} // namespace cas
