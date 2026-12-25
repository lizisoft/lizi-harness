#import <Cocoa/Cocoa.h>
#import <dispatch/dispatch.h>
#import <signal.h>

static NSString *LiziStringFromUTF8(const char *value, NSString *fallback) {
    if (!value) {
        return fallback;
    }
    NSString *decoded = [NSString stringWithUTF8String:value];
    return decoded ?: fallback;
}

static void LiziActivateApp(NSApplication *app) {
    if (@available(macOS 14.0, *)) {
        [app activate];
    } else {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        [app activateIgnoringOtherApps:YES];
#pragma clang diagnostic pop
    }
}

static void LiziShowModalAlert(NSString *title, NSString *message) {
    NSApplication *app = [NSApplication sharedApplication];
    [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
    LiziActivateApp(app);

    NSAlert *alert = [[NSAlert alloc] init];
    alert.alertStyle = NSAlertStyleCritical;
    alert.messageText = title ?: @"栗子 Harness";
    alert.informativeText = message ?: @"";
    [alert addButtonWithTitle:@"确定"];
    [alert runModal];
}

int lizi_macos_open_url(const char *url_utf8) {
    @autoreleasepool {
        NSString *urlString = LiziStringFromUTF8(url_utf8, nil);
        if (urlString.length == 0) {
            return 0;
        }
        NSURL *url = [NSURL URLWithString:urlString];
        if (!url) {
            return 0;
        }
        return [[NSWorkspace sharedWorkspace] openURL:url] ? 1 : 0;
    }
}

void lizi_macos_show_error(const char *title_utf8, const char *message_utf8) {
    @autoreleasepool {
        NSString *title = LiziStringFromUTF8(title_utf8, @"栗子 Harness");
        NSString *message = LiziStringFromUTF8(message_utf8, @"发生未知错误");
        LiziShowModalAlert(title, message);
    }
}

typedef int (*LiziFinishedCallback)(void *ctx);

@interface LiziTrayDelegate : NSObject <NSApplicationDelegate>
@property (nonatomic, copy) NSString *url;
@property (nonatomic, assign) BOOL noOpen;
@property (nonatomic, assign) LiziFinishedCallback isFinished;
@property (nonatomic, assign) void *callbackContext;
@property (nonatomic, strong) NSStatusItem *statusItem;
@property (nonatomic, strong) NSTimer *pollTimer;
@property (nonatomic, strong) dispatch_source_t sigintSource;
@property (nonatomic, strong) dispatch_source_t sigtermSource;
@property (nonatomic, assign) BOOL stopping;
- (void)stopLoop;
@end

@implementation LiziTrayDelegate

- (void)openStudio {
    NSURL *target = [NSURL URLWithString:self.url ?: @""];
    if (!target || ![[NSWorkspace sharedWorkspace] openURL:target]) {
        LiziShowModalAlert(@"栗子 Harness", @"无法使用默认浏览器打开工作台。");
    }
}

- (void)installSignalSource:(int)sig assignTo:(dispatch_source_t __strong *)slot {
    signal(sig, SIG_IGN);
    dispatch_source_t source = dispatch_source_create(
        DISPATCH_SOURCE_TYPE_SIGNAL,
        (uintptr_t)sig,
        0,
        dispatch_get_main_queue()
    );
    if (!source) {
        return;
    }
    __weak typeof(self) weakSelf = self;
    dispatch_source_set_event_handler(source, ^{
        [weakSelf stopLoop];
    });
    dispatch_resume(source);
    *slot = source;
}

- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;

    NSStatusBar *bar = [NSStatusBar systemStatusBar];
    self.statusItem = [bar statusItemWithLength:NSVariableStatusItemLength];
    if (self.statusItem.button) {
        self.statusItem.button.title = @"栗子";
        self.statusItem.button.toolTip = [NSString stringWithFormat:@"栗子 Harness  %@", self.url ?: @""];
    }

    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"栗子 Harness"];

    NSMenuItem *titleItem = [[NSMenuItem alloc] initWithTitle:@"栗子 Harness" action:nil keyEquivalent:@""];
    titleItem.enabled = NO;
    [menu addItem:titleItem];

    NSMenuItem *openItem = [[NSMenuItem alloc] initWithTitle:@"打开工作台" action:@selector(onOpen:) keyEquivalent:@""];
    openItem.target = self;
    [menu addItem:openItem];

    NSMenuItem *copyItem = [[NSMenuItem alloc] initWithTitle:@"复制工作台地址" action:@selector(onCopy:) keyEquivalent:@""];
    copyItem.target = self;
    [menu addItem:copyItem];

    [menu addItem:[NSMenuItem separatorItem]];

    NSMenuItem *exitItem = [[NSMenuItem alloc] initWithTitle:@"退出服务" action:@selector(onExit:) keyEquivalent:@""];
    exitItem.target = self;
    [menu addItem:exitItem];

    self.statusItem.menu = menu;

    __weak typeof(self) weakSelf = self;
    self.pollTimer = [NSTimer scheduledTimerWithTimeInterval:0.25
                                                     repeats:YES
                                                       block:^(NSTimer * _Nonnull timer) {
        (void)timer;
        __strong typeof(weakSelf) strongSelf = weakSelf;
        if (!strongSelf) {
            return;
        }
        if (strongSelf.isFinished && strongSelf.isFinished(strongSelf.callbackContext)) {
            [strongSelf stopLoop];
        }
    }];

    dispatch_source_t sigint = nil;
    dispatch_source_t sigterm = nil;
    [self installSignalSource:SIGINT assignTo:&sigint];
    [self installSignalSource:SIGTERM assignTo:&sigterm];
    self.sigintSource = sigint;
    self.sigtermSource = sigterm;

    if (!self.noOpen) {
        [self openStudio];
    }
}

- (void)onOpen:(id)sender {
    (void)sender;
    [self openStudio];
}

- (void)onCopy:(id)sender {
    (void)sender;
    if (self.url.length == 0) {
        return;
    }
    NSPasteboard *pasteboard = [NSPasteboard generalPasteboard];
    [pasteboard clearContents];
    [pasteboard setString:self.url forType:NSPasteboardTypeString];
}

- (void)onExit:(id)sender {
    (void)sender;
    [self stopLoop];
}

- (BOOL)applicationShouldHandleReopen:(NSApplication *)sender hasVisibleWindows:(BOOL)flag {
    (void)sender;
    (void)flag;
    [self openStudio];
    return NO;
}

- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    (void)sender;
    [self stopLoop];
    return NSTerminateCancel;
}

- (void)stopLoop {
    if (self.stopping) {
        return;
    }
    self.stopping = YES;

    if (self.pollTimer) {
        [self.pollTimer invalidate];
        self.pollTimer = nil;
    }
    if (self.sigintSource) {
        dispatch_source_cancel(self.sigintSource);
        self.sigintSource = nil;
    }
    if (self.sigtermSource) {
        dispatch_source_cancel(self.sigtermSource);
        self.sigtermSource = nil;
    }
    if (self.statusItem) {
        [[NSStatusBar systemStatusBar] removeStatusItem:self.statusItem];
        self.statusItem = nil;
    }

    NSApplication *app = [NSApplication sharedApplication];
    [app stop:nil];
    NSEvent *event = [NSEvent otherEventWithType:NSEventTypeApplicationDefined
                                        location:NSZeroPoint
                                   modifierFlags:0
                                       timestamp:0
                                    windowNumber:0
                                         context:nil
                                         subtype:0
                                           data1:0
                                           data2:0];
    if (event) {
        [app postEvent:event atStart:YES];
    }
}

@end

int lizi_macos_run_tray(
    const char *url_utf8,
    int no_open,
    LiziFinishedCallback is_server_finished,
    void *ctx
) {
    @autoreleasepool {
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];

        LiziTrayDelegate *delegate = [[LiziTrayDelegate alloc] init];
        delegate.url = LiziStringFromUTF8(url_utf8, @"");
        delegate.noOpen = (no_open != 0);
        delegate.isFinished = is_server_finished;
        delegate.callbackContext = ctx;

        app.delegate = delegate;
        [app run];
        app.delegate = nil;
        return 0;
    }
}
