#import <Cocoa/Cocoa.h>
#import <WebKit/WebKit.h>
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

static BOOL LiziIsHTTPURL(NSURL *url) {
    NSString *scheme = url.scheme.lowercaseString;
    return [scheme isEqualToString:@"http"] || [scheme isEqualToString:@"https"];
}

static BOOL LiziIsStudioURL(NSURL *url, NSString *studioURL) {
    NSURL *origin = [NSURL URLWithString:studioURL];
    return url && origin && [url.scheme.lowercaseString isEqualToString:origin.scheme] &&
           [url.host.lowercaseString isEqualToString:origin.host] &&
           [(url.port ?: @80) isEqual:(origin.port ?: @80)] && !url.user && !url.password;
}

static NSString *LiziActivationPortName(NSString *urlString) {
    NSURL *url = [NSURL URLWithString:urlString];
    return [NSString stringWithFormat:@"io.liziharness.studio.activate.%@", url.port ?: @0];
}

int lizi_macos_focus_existing(const char *url_utf8) {
    @autoreleasepool {
        NSString *name = LiziActivationPortName(LiziStringFromUTF8(url_utf8, @""));
        CFMessagePortRef remote = CFMessagePortCreateRemote(NULL, (__bridge CFStringRef)name);
        if (!remote) {
            return 0;
        }
        SInt32 result = CFMessagePortSendRequest(remote, 1, NULL, 0.2, 0, NULL, NULL);
        CFRelease(remote);
        return result == kCFMessagePortSuccess;
    }
}

static void LiziShowModalAlert(NSString *title, NSString *message) {
    NSApplication *app = [NSApplication sharedApplication];
    LiziActivateApp(app);

    NSAlert *alert = [[NSAlert alloc] init];
    alert.alertStyle = NSAlertStyleCritical;
    alert.messageText = title ?: @"栗子工作台";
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
        NSString *title = LiziStringFromUTF8(title_utf8, @"栗子工作台");
        NSString *message = LiziStringFromUTF8(message_utf8, @"发生未知错误");
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
        LiziShowModalAlert(title, message);
    }
}

typedef int (*LiziFinishedCallback)(void *ctx);

@interface LiziTrayDelegate : NSObject <NSApplicationDelegate, NSWindowDelegate, WKNavigationDelegate, WKUIDelegate>
@property (nonatomic, copy) NSString *url;
@property (nonatomic, assign) BOOL noOpen;
@property (nonatomic, assign) BOOL browserOnly;
@property (nonatomic, assign) LiziFinishedCallback isFinished;
@property (nonatomic, assign) void *callbackContext;
@property (nonatomic, strong) NSStatusItem *statusItem;
@property (nonatomic, strong) NSWindow *window;
@property (nonatomic, strong) WKWebView *webView;
@property (nonatomic, strong) NSTimer *pollTimer;
@property (nonatomic, strong) dispatch_source_t sigintSource;
@property (nonatomic, strong) dispatch_source_t sigtermSource;
@property (nonatomic, assign) BOOL stopping;
- (void)stopLoop;
- (void)openDefault;
@end

static CFDataRef LiziActivateExisting(CFMessagePortRef port, SInt32 messageID, CFDataRef data, void *info) {
    (void)port;
    (void)data;
    if (messageID == 1) {
        LiziTrayDelegate *delegate = (__bridge LiziTrayDelegate *)info;
        if (!delegate.stopping) {
            [delegate openDefault];
        }
    }
    return NULL;
}

@implementation LiziTrayDelegate

- (void)openInBrowser {
    NSURL *target = [NSURL URLWithString:self.url ?: @""];
    if (!target || ![[NSWorkspace sharedWorkspace] openURL:target]) {
        LiziShowModalAlert(@"栗子工作台", @"无法使用默认浏览器打开工作台。");
    }
}

- (void)installMainMenu {
    NSMenu *mainMenu = [[NSMenu alloc] init];

    NSMenuItem *appMenuItem = [[NSMenuItem alloc] init];
    NSMenu *appMenu = [[NSMenu alloc] initWithTitle:@"栗子工作台"];
    [appMenu addItemWithTitle:@"隐藏 栗子工作台" action:@selector(hide:) keyEquivalent:@"h"];
    [appMenu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *quitItem = [appMenu addItemWithTitle:@"退出服务" action:@selector(onExit:) keyEquivalent:@"q"];
    quitItem.target = self;
    appMenuItem.submenu = appMenu;
    [mainMenu addItem:appMenuItem];

    NSMenuItem *editMenuItem = [[NSMenuItem alloc] init];
    NSMenu *editMenu = [[NSMenu alloc] initWithTitle:@"编辑"];
    [editMenu addItemWithTitle:@"撤销" action:@selector(undo:) keyEquivalent:@"z"];
    NSMenuItem *redoItem = [editMenu addItemWithTitle:@"重做" action:@selector(redo:) keyEquivalent:@"Z"];
    redoItem.keyEquivalentModifierMask = NSEventModifierFlagCommand | NSEventModifierFlagShift;
    [editMenu addItem:[NSMenuItem separatorItem]];
    [editMenu addItemWithTitle:@"剪切" action:@selector(cut:) keyEquivalent:@"x"];
    [editMenu addItemWithTitle:@"复制" action:@selector(copy:) keyEquivalent:@"c"];
    [editMenu addItemWithTitle:@"粘贴" action:@selector(paste:) keyEquivalent:@"v"];
    [editMenu addItemWithTitle:@"全选" action:@selector(selectAll:) keyEquivalent:@"a"];
    editMenuItem.submenu = editMenu;
    [mainMenu addItem:editMenuItem];

    NSMenuItem *windowMenuItem = [[NSMenuItem alloc] init];
    NSMenu *windowMenu = [[NSMenu alloc] initWithTitle:@"窗口"];
    [windowMenu addItemWithTitle:@"最小化" action:@selector(performMiniaturize:) keyEquivalent:@"m"];
    [windowMenu addItemWithTitle:@"关闭窗口" action:@selector(performClose:) keyEquivalent:@"w"];
    windowMenuItem.submenu = windowMenu;
    [mainMenu addItem:windowMenuItem];

    [NSApplication sharedApplication].mainMenu = mainMenu;
}

- (void)ensureWindow {
    if (self.window) {
        return;
    }
    NSRect visible = [NSScreen mainScreen] ? [NSScreen mainScreen].visibleFrame : NSMakeRect(0, 0, 1440, 900);
    CGFloat width = MIN(1280.0, visible.size.width * 0.92);
    CGFloat height = MIN(820.0, visible.size.height * 0.92);
    NSRect frame = NSMakeRect(0, 0, width, height);

    NSWindowStyleMask mask = NSWindowStyleMaskTitled |
                             NSWindowStyleMaskClosable |
                             NSWindowStyleMaskMiniaturizable |
                             NSWindowStyleMaskResizable;
    NSWindow *window = [[NSWindow alloc] initWithContentRect:frame
                                                   styleMask:mask
                                                     backing:NSBackingStoreBuffered
                                                       defer:NO];
    window.title = @"栗子工作台";
    window.minSize = NSMakeSize(820.0, 560.0);
    window.releasedWhenClosed = NO;
    window.backgroundColor = [NSColor colorWithRed:1.0 green:(247.0 / 255.0) blue:(238.0 / 255.0) alpha:1.0];
    window.delegate = self;
    [window center];

    WKWebViewConfiguration *config = [[WKWebViewConfiguration alloc] init];
    WKWebView *webView = [[WKWebView alloc] initWithFrame:window.contentView.bounds configuration:config];
    webView.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    webView.navigationDelegate = self;
    webView.UIDelegate = self;
    [window.contentView addSubview:webView];

    NSURL *target = [NSURL URLWithString:self.url ?: @""];
    if (target) {
        [webView loadRequest:[NSURLRequest requestWithURL:target]];
    }

    self.window = window;
    self.webView = webView;
}

- (void)showStudioWindow {
    [self ensureWindow];
    NSApplication *app = [NSApplication sharedApplication];
    [app setActivationPolicy:NSApplicationActivationPolicyRegular];
    [self.window makeKeyAndOrderFront:nil];
    LiziActivateApp(app);
}

- (void)openDefault {
    if (self.browserOnly) {
        [self openInBrowser];
    } else {
        [self showStudioWindow];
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
    [self installMainMenu];

    NSStatusBar *bar = [NSStatusBar systemStatusBar];
    self.statusItem = [bar statusItemWithLength:NSVariableStatusItemLength];
    if (self.statusItem.button) {
        self.statusItem.button.title = @"栗子";
        self.statusItem.button.toolTip = [NSString stringWithFormat:@"栗子工作台  %@", self.url ?: @""];
    }

    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"栗子工作台"];

    NSMenuItem *titleItem = [[NSMenuItem alloc] initWithTitle:@"栗子工作台" action:nil keyEquivalent:@""];
    titleItem.enabled = NO;
    [menu addItem:titleItem];

    NSMenuItem *openItem = [[NSMenuItem alloc] initWithTitle:@"打开工作台窗口" action:@selector(onOpen:) keyEquivalent:@""];
    openItem.target = self;
    [menu addItem:openItem];

    NSMenuItem *browserItem = [[NSMenuItem alloc] initWithTitle:@"在浏览器中打开" action:@selector(onOpenBrowser:) keyEquivalent:@""];
    browserItem.target = self;
    [menu addItem:browserItem];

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
        [self openDefault];
    }
}

- (void)onOpen:(id)sender {
    (void)sender;
    [self openDefault];
}

- (void)onOpenBrowser:(id)sender {
    (void)sender;
    [self openInBrowser];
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

- (BOOL)windowShouldClose:(NSWindow *)sender {
    [sender orderOut:nil];
    return NO;
}

- (BOOL)applicationShouldHandleReopen:(NSApplication *)sender hasVisibleWindows:(BOOL)flag {
    (void)sender;
    (void)flag;
    [self openDefault];
    return NO;
}

- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    (void)sender;
    [self stopLoop];
    return NSTerminateCancel;
}

- (void)webView:(WKWebView *)webView
    decidePolicyForNavigationAction:(WKNavigationAction *)navigationAction
    decisionHandler:(void (^)(WKNavigationActionPolicy))decisionHandler {
    (void)webView;
    NSURL *url = navigationAction.request.URL;
    if (LiziIsStudioURL(url, self.url)) {
        decisionHandler(WKNavigationActionPolicyAllow);
        return;
    }
    if (LiziIsHTTPURL(url) && navigationAction.navigationType == WKNavigationTypeLinkActivated) {
        [[NSWorkspace sharedWorkspace] openURL:url];
    }
    decisionHandler(WKNavigationActionPolicyCancel);
}

- (WKWebView *)webView:(WKWebView *)webView
    createWebViewWithConfiguration:(WKWebViewConfiguration *)configuration
    forNavigationAction:(WKNavigationAction *)navigationAction
    windowFeatures:(WKWindowFeatures *)windowFeatures {
    (void)webView;
    (void)configuration;
    (void)windowFeatures;
    NSURL *url = navigationAction.request.URL;
    if (LiziIsHTTPURL(url) && navigationAction.navigationType == WKNavigationTypeLinkActivated) {
        [[NSWorkspace sharedWorkspace] openURL:url];
    }
    return nil;
}

- (void)webView:(WKWebView *)webView
    runJavaScriptAlertPanelWithMessage:(NSString *)message
    initiatedByFrame:(WKFrameInfo *)frame
    completionHandler:(void (^)(void))completionHandler {
    (void)webView;
    (void)frame;
    NSAlert *alert = [[NSAlert alloc] init];
    alert.messageText = @"栗子工作台";
    alert.informativeText = message ?: @"";
    [alert addButtonWithTitle:@"确定"];
    [alert runModal];
    completionHandler();
}

- (void)webView:(WKWebView *)webView
    runJavaScriptConfirmPanelWithMessage:(NSString *)message
    initiatedByFrame:(WKFrameInfo *)frame
    completionHandler:(void (^)(BOOL))completionHandler {
    (void)webView;
    (void)frame;
    NSAlert *alert = [[NSAlert alloc] init];
    alert.messageText = @"栗子工作台";
    alert.informativeText = message ?: @"";
    [alert addButtonWithTitle:@"确定"];
    [alert addButtonWithTitle:@"取消"];
    NSModalResponse response = [alert runModal];
    completionHandler(response == NSAlertFirstButtonReturn);
}

- (void)webView:(WKWebView *)webView
    runOpenPanelWithParameters:(WKOpenPanelParameters *)parameters
    initiatedByFrame:(WKFrameInfo *)frame
    completionHandler:(void (^)(NSArray<NSURL *> * _Nullable))completionHandler {
    (void)webView;
    (void)frame;
    NSOpenPanel *panel = [NSOpenPanel openPanel];
    panel.allowsMultipleSelection = parameters.allowsMultipleSelection;
    panel.canChooseDirectories = parameters.allowsDirectories;
    panel.canChooseFiles = YES;
    if ([panel runModal] == NSModalResponseOK) {
        completionHandler(panel.URLs);
    } else {
        completionHandler(nil);
    }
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
    if (self.webView) {
        self.webView.navigationDelegate = nil;
        self.webView.UIDelegate = nil;
        [self.webView stopLoading];
        [self.webView removeFromSuperview];
        self.webView = nil;
    }
    if (self.window) {
        self.window.delegate = nil;
        [self.window orderOut:nil];
        [self.window close];
        self.window = nil;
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
    int browser_only,
    LiziFinishedCallback is_server_finished,
    void *ctx
) {
    @autoreleasepool {
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];

        LiziTrayDelegate *delegate = [[LiziTrayDelegate alloc] init];
        delegate.url = LiziStringFromUTF8(url_utf8, @"");
        delegate.noOpen = (no_open != 0);
        delegate.browserOnly = (browser_only != 0);
        delegate.isFinished = is_server_finished;
        delegate.callbackContext = ctx;

        app.delegate = delegate;
        // Reusing the service from another direct launcher should activate its existing window.
        NSString *activationName = LiziActivationPortName(delegate.url);
        CFMessagePortContext portContext = {0, (__bridge void *)delegate, NULL, NULL, NULL};
        CFMessagePortRef activationPort = CFMessagePortCreateLocal(NULL, (__bridge CFStringRef)activationName,
                                                                  LiziActivateExisting, &portContext, NULL);
        CFRunLoopSourceRef activationSource = activationPort ? CFMessagePortCreateRunLoopSource(NULL, activationPort, 0) : NULL;
        if (activationSource) {
            CFRunLoopAddSource(CFRunLoopGetMain(), activationSource, kCFRunLoopCommonModes);
        }
        [app run];
        if (activationSource) {
            CFRunLoopRemoveSource(CFRunLoopGetMain(), activationSource, kCFRunLoopCommonModes);
            CFRelease(activationSource);
        }
        if (activationPort) {
            CFMessagePortInvalidate(activationPort);
            CFRelease(activationPort);
        }
        app.delegate = nil;
        return 0;
    }
}
