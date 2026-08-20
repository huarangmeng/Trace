// M0 冒烟用的合并 bridging header：把 swift-bridge 生成的核心头与
// crate 专属头都引入，供 swiftc -import-objc-header 使用。
#include "SwiftBridgeCore.h"
#include "trace-core/trace-core.h"
