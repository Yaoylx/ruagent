// Minimal C-ABI bridge to SMAppService (plan nov29-mac-service §5).
// Everything is gated behind @available(macOS 13.0): older systems get
// the unsupported code, never a crash. Called only on background threads
// (the calls are synchronous XPC round-trips to smd).

#import <Foundation/Foundation.h>
#import <ServiceManagement/ServiceManagement.h>
#include <stdatomic.h>

static atomic_bool unregisterPending = false;

int ru_sm_pending(void) { return atomic_load(&unregisterPending) ? 1 : 0; }

static NSString *copyError(NSError *error) {
    if (error == nil) {
        return nil;
    }
    return [NSString stringWithFormat:@"%@ (%ld) %@", error.domain, (long)error.code, error.localizedDescription];
}

// Returns a malloc'd copy the caller frees with ru_sm_free_string.
static char *copy_out(NSString *text) {
    if (text == nil) {
        return NULL;
    }
    return strdup([text UTF8String]);
}

int ru_sm_supported(void) {
    if (@available(macOS 13.0, *)) {
        return 1;
    }
    return 0;
}

// 0 notRegistered, 1 enabled, 2 requiresApproval, 3 notFound,
// -1 unsupported on this system, -2 unexpected status value.
int ru_sm_agent_status(const char *plist_name) {
    if (@available(macOS 13.0, *)) {
        @autoreleasepool {
            NSString *name = [NSString stringWithUTF8String:plist_name];
            SMAppService *service = [SMAppService agentServiceWithPlistName:name];
            switch (service.status) {
            case SMAppServiceStatusNotRegistered:
                return 0;
            case SMAppServiceStatusEnabled:
                return 1;
            case SMAppServiceStatusRequiresApproval:
                return 2;
            case SMAppServiceStatusNotFound:
                return 3;
            default:
                return -2;
            }
        }
    }
    return -1;
}

// 1 success, 0 failure (error_out may carry detail), -1 unsupported.
int ru_sm_register(const char *plist_name, char **error_out) {
    if (@available(macOS 13.0, *)) {
        @autoreleasepool {
            NSString *name = [NSString stringWithUTF8String:plist_name];
            SMAppService *service = [SMAppService agentServiceWithPlistName:name];
            NSError *error = nil;
            BOOL ok = [service registerAndReturnError:&error];
            if (!ok && error_out != NULL) {
                *error_out = copy_out(copyError(error));
            }
            return ok ? 1 : 0;
        }
    }
    return -1;
}

int ru_sm_unregister(const char *plist_name, char **error_out) {
    if (@available(macOS 13.0, *)) {
        @autoreleasepool {
            NSString *name = [NSString stringWithUTF8String:plist_name];
            SMAppService *service = [SMAppService agentServiceWithPlistName:name];
            atomic_store(&unregisterPending, true);
            dispatch_semaphore_t completed = dispatch_semaphore_create(0);
            __block NSError *result = nil;
            [service unregisterWithCompletionHandler:^(NSError *error) {
                result = error;
                atomic_store(&unregisterPending, false);
                dispatch_semaphore_signal(completed);
            }];
            if (dispatch_semaphore_wait(completed, dispatch_time(DISPATCH_TIME_NOW, 30 * NSEC_PER_SEC)) != 0) {
                if (error_out != NULL) *error_out = copy_out(@"注销 30 秒未完成，结果未知。完成前禁止再次操作，请重新检查。");
                return 0;
            }
            if (result != nil && error_out != NULL) *error_out = copy_out(copyError(result));
            return result == nil ? 1 : 0;
        }
    }
    return -1;
}

void ru_sm_open_login_items(void) {
    if (@available(macOS 13.0, *)) {
        [SMAppService openSystemSettingsLoginItems];
    }
}

void ru_sm_free_string(char *ptr) {
    free(ptr);
}
