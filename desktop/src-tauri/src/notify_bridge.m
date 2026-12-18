// UserNotifications bridge (plan stop-notifications): the desktop app's
// own bundle identity is the ONLY notification identity — the GUI
// (authorization request, click routing) and the one-shot poster mode
// (`--notify-post`, spawned by the daemon while the app may be quit) are
// the same executable in the same bundle, so macOS attributes every
// banner and every click to ruagent.app. Nothing here activates the app
// or grabs focus; posting is a plain UNUserNotificationCenter add.
//
// C ABI, ARC, weak-linked against UserNotifications so a macOS without it
// degrades instead of crashing (same pattern as sm_bridge.m).

#import <Foundation/Foundation.h>
#import <UserNotifications/UserNotifications.h>

// The click callback the shell installs once at startup. `json` is a
// malloc-free copy of the notification's userInfo serialized as JSON
// (only opaque ids — never user content). Called on the main runloop.
typedef void (*ru_notify_tap_handler)(const char *json);

static ru_notify_tap_handler gTapHandler = NULL;
static char *gPendingTap = NULL; // cold-start staging, freed when consumed

@interface RUNotifyDelegate : NSObject <UNUserNotificationCenterDelegate>
@end

@implementation RUNotifyDelegate

- (void)userNotificationCenter:(UNUserNotificationCenter *)center
    didReceiveNotificationResponse:(UNNotificationResponse *)response
             withCompletionHandler:(void (^)(void))completionHandler {
    NSDictionary *info = response.notification.request.content.userInfo;
    // Cold-start: the app may have been launched BY this click, before
    // the Rust side or the webview is ready. The response is staged and
    // consumed exactly once — never dropped, never guessed.
    if ([info isKindOfClass:[NSDictionary class]]) {
        NSError *error = nil;
        NSData *data = [NSJSONSerialization dataWithJSONObject:info options:0 error:&error];
        if (data != nil) {
            NSString *json = [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding];
            if (gTapHandler != NULL) {
                gTapHandler([json UTF8String]);
            } else {
                free(gPendingTap);
                gPendingTap = strdup([json UTF8String]);
            }
        }
    }
    completionHandler();
}

// A visible, focus-stealing-free presentation even while the app is in
// the foreground: the user looking at the session still gets a
// perceivable banner (plan decision 1 — no presence suppression).
- (void)userNotificationCenter:(UNUserNotificationCenter *)center
       willPresentNotification:(UNNotification *)notification
         withCompletionHandler:(void (^)(UNNotificationPresentationOptions))completionHandler {
    if (@available(macOS 11.0, *)) {
        completionHandler(UNNotificationPresentationOptionBanner | UNNotificationPresentationOptionSound);
    } else {
        completionHandler(UNNotificationPresentationOptionBanner | UNNotificationPresentationOptionList | UNNotificationPresentationOptionSound);
    }
}

@end

static RUNotifyDelegate *gDelegate = nil;
static UNUserNotificationCenter *center(void) {
    return [UNUserNotificationCenter currentNotificationCenter];
}

// Installs the delegate (idempotent) and the tap handler. Must run early
// in process startup: a cold-start click response is delivered right
// after launch, and the delegate must already exist to receive it.
void ru_notify_install(ru_notify_tap_handler handler) {
    gTapHandler = handler;
    if (gDelegate == nil) {
        gDelegate = [[RUNotifyDelegate alloc] init];
    }
    center().delegate = gDelegate;
}

// Takes the staged cold-start tap, if any (ownership moves to the caller;
// free with ru_notify_free_string). NULL when nothing is staged.
char *ru_notify_take_pending_tap(void) {
    char *tap = gPendingTap;
    gPendingTap = NULL;
    return tap;
}

void ru_notify_free_string(char *text) {
    free(text);
}

// Plain function-pointer completions (C ABI cannot carry ObjC blocks):
// every asynchronous entry takes `completion` + `context` and invokes
// completion(context, …) exactly once, on whatever queue UN uses. The
// Rust side keeps the context alive across the call.

typedef void (*ru_notify_text_completion)(void *context, const char *text);
typedef void (*ru_notify_flag_completion)(void *context, int flag);

// The authorization truth as the system sees it RIGHT NOW. The callback
// receives one of: "notDetermined" "denied" "authorized" "provisional"
// "ephemeral" "unknown" — never cached, never requested implicitly.
void ru_notify_authorization(ru_notify_text_completion completion, void *context) {
    [center() getNotificationSettingsWithCompletionHandler:^(UNNotificationSettings *settings) {
        const char *state = "unknown";
        switch (settings.authorizationStatus) {
        case UNAuthorizationStatusNotDetermined: state = "notDetermined"; break;
        case UNAuthorizationStatusDenied: state = "denied"; break;
        case UNAuthorizationStatusAuthorized: state = "authorized"; break;
        case UNAuthorizationStatusProvisional: state = "provisional"; break;
        default: state = "unknown"; break;
        }
        completion(context, state);
    }];
}

// The EXPLICIT authorization request — only ever called from the GUI's
// user-initiated "开启通知" button. The daemon never triggers this.
void ru_notify_request_authorization(ru_notify_flag_completion completion, void *context) {
    [center() requestAuthorizationWithOptions:(UNAuthorizationOptionAlert | UNAuthorizationOptionSound)
                            completionHandler:^(BOOL granted, NSError *error) {
        completion(context, granted ? 1 : 0);
    }];
}

// Posts one banner. The request identifier is the notice id (dedupe and
// retraction key), the thread the full session id. `completion` receives
// NULL on success or a malloc'd error string. The caller owns the runloop.
void ru_notify_post(const char *identifier, const char *body, const char *thread,
                    const char *userinfo_json, ru_notify_text_completion completion, void *context) {
    UNMutableNotificationContent *content = [[UNMutableNotificationContent alloc] init];
    content.title = @"ruagent";
    content.body = [NSString stringWithUTF8String:body];
    content.sound = [UNNotificationSound defaultSound];
    if (thread != NULL) {
        content.threadIdentifier = [NSString stringWithUTF8String:thread];
    }
    if (userinfo_json != NULL) {
        NSData *data = [[NSString stringWithUTF8String:userinfo_json] dataUsingEncoding:NSUTF8StringEncoding];
        NSDictionary *info = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
        if ([info isKindOfClass:[NSDictionary class]]) {
            content.userInfo = info;
        }
    }
    UNNotificationRequest *request =
        [UNNotificationRequest requestWithIdentifier:[NSString stringWithUTF8String:identifier]
                                              content:content
                                              trigger:nil];
    [center() addNotificationRequest:request withCompletionHandler:^(NSError *error) {
        if (error == nil) {
            completion(context, NULL);
        } else {
            completion(context, strdup([[NSString stringWithFormat:@"%@ (%ld)", error.localizedDescription, (long)error.code] UTF8String]));
        }
    }];
}

// Withdraws delivered banners by notice id (question answered/expired).
void ru_notify_retract(const char **identifiers, int count) {
    NSMutableArray<NSString *> *ids = [NSMutableArray arrayWithCapacity:(NSUInteger)count];
    for (int index = 0; index < count; index++) {
        [ids addObject:[NSString stringWithUTF8String:identifiers[index]]];
    }
    [center() removeDeliveredNotificationsWithIdentifiers:ids];
    [center() removePendingNotificationRequestsWithIdentifiers:ids];
}
