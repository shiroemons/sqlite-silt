import CSilt
import Foundation

/// Structured error thrown by `SiltIndex` and `SiltRegistry` operations.
public enum SiltError: Error, LocalizedError, Sendable, Equatable {
    case nullPointer(String)
    case invalidUTF8(String)
    case openFailed(String)
    case invalidQuery(String)
    case verificationFailed(String)
    case notFound(String)
    case internalError(String)
    case panicTrapped(String)
    case closed

    public var errorDescription: String? {
        switch self {
        case .nullPointer(let msg),
             .invalidUTF8(let msg),
             .openFailed(let msg),
             .invalidQuery(let msg),
             .verificationFailed(let msg),
             .notFound(let msg),
             .internalError(let msg),
             .panicTrapped(let msg):
            return msg
        case .closed:
            return "Silt handle has already been closed"
        }
    }

    static func from(code: Int32, message: String) -> SiltError {
        switch SiltStatus(rawValue: UInt32(bitPattern: code)) {
        case SILT_ERR_NULL_PTR:
            return .nullPointer(message)
        case SILT_ERR_INVALID_UTF8:
            return .invalidUTF8(message)
        case SILT_ERR_OPEN:
            return .openFailed(message)
        case SILT_ERR_QUERY:
            return .invalidQuery(message)
        case SILT_ERR_VERIFY:
            return .verificationFailed(message)
        case SILT_ERR_NOT_FOUND:
            return .notFound(message)
        case SILT_ERR_PANIC:
            return .panicTrapped(message)
        default:
            return .internalError(message)
        }
    }
}

func consumeOwnedCString(_ ptr: UnsafeMutablePointer<CChar>?) -> String? {
    guard let ptr else { return nil }
    defer { silt_string_free(ptr) }
    return String(cString: ptr)
}
