#import <Cocoa/Cocoa.h>
#import <WebKit/WebKit.h>

static NSWindow *mainWindow;
static NSURL *homeURL;
static NSMutableArray *browserWindows;

@interface RelayDelegate : NSObject <NSApplicationDelegate, WKNavigationDelegate>
@end
@implementation RelayDelegate
- (BOOL)applicationShouldTerminateAfterLastWindowClosed:(NSApplication *)app { return YES; }
- (void)applicationWillTerminate:(NSNotification *)note { [NSApp stop:nil]; }
- (void)webView:(WKWebView *)view decidePolicyForNavigationAction:(WKNavigationAction *)action decisionHandler:(void (^)(WKNavigationActionPolicy))finish {
    NSURL *u = action.request.URL;
    BOOL local = [u.scheme isEqual:homeURL.scheme] && [u.host isEqual:homeURL.host] && [u.port isEqual:homeURL.port];
    if (!local && action.navigationType == WKNavigationTypeLinkActivated && ([u.scheme isEqual:@"https"] || [u.scheme isEqual:@"http"])) {
        [[NSWorkspace sharedWorkspace] openURL:u];
    }
    finish(local ? WKNavigationActionPolicyAllow : WKNavigationActionPolicyCancel);
}
@end

@interface RelayBrowser : NSWindowController <NSTextFieldDelegate,WKNavigationDelegate,NSWindowDelegate>
@property(strong) WKWebView *web;
@property(strong) NSTextField *address;
@end
@implementation RelayBrowser
- (void)loadURL:(NSURL *)url { [self.web loadRequest:[NSURLRequest requestWithURL:url]]; }
- (void)go:(id)sender {
    NSString *s = [self.address.stringValue stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    if (![s containsString:@"://"]) s = [@"https://" stringByAppendingString:s];
    NSURL *u = [NSURL URLWithString:s];
    if (u.host && ([u.scheme isEqual:@"http"] || [u.scheme isEqual:@"https"])) [self loadURL:u];
}
- (void)back:(id)sender { [self.web goBack]; }
- (void)forward:(id)sender { [self.web goForward]; }
- (void)reload:(id)sender { [self.web reload]; }
- (void)webView:(WKWebView *)w didCommitNavigation:(WKNavigation *)n { self.address.stringValue = w.URL.absoluteString ?: @""; }
- (void)webView:(WKWebView *)w didFinishNavigation:(WKNavigation *)n { self.window.title = w.title ?: @"Relay 브라우저"; }
- (void)webView:(WKWebView *)w didFailProvisionalNavigation:(WKNavigation *)n withError:(NSError *)e {
    if (e.code != NSURLErrorCancelled) self.window.title = [@"불러오기 실패 · " stringByAppendingString:e.localizedDescription];
}
- (void)webView:(WKWebView *)w decidePolicyForNavigationAction:(WKNavigationAction *)a decisionHandler:(void (^)(WKNavigationActionPolicy))reply {
    NSURL *u=a.request.URL;
    BOOL ok=[u.scheme isEqual:@"http"] || [u.scheme isEqual:@"https"];
    if (ok && !a.targetFrame && a.navigationType==WKNavigationTypeLinkActivated) { [self loadURL:u]; ok=NO; }
    reply(ok?WKNavigationActionPolicyAllow:WKNavigationActionPolicyCancel);
}
- (void)windowWillClose:(NSNotification *)n { [browserWindows removeObject:self]; }
@end

static NSWindow *makeWindow(CGFloat width, CGFloat height, NSString *title) {
    NSWindow *w = [[NSWindow alloc] initWithContentRect:NSMakeRect(0,0,width,height)
        styleMask:NSWindowStyleMaskTitled|NSWindowStyleMaskClosable|NSWindowStyleMaskMiniaturizable|NSWindowStyleMaskResizable
        backing:NSBackingStoreBuffered defer:NO];
    w.title=title; w.releasedWhenClosed=NO; [w center]; return w;
}
static NSButton *navButton(NSString *title,id target,SEL sel) {
    return [NSButton buttonWithTitle:title target:target action:sel];
}
void relay_browser(const char *address) {
    NSURL *u = [NSURL URLWithString:[NSString stringWithUTF8String:address]];
    dispatch_async(dispatch_get_main_queue(), ^{
        RelayBrowser *c=[[RelayBrowser alloc] initWithWindow:makeWindow(1040,720,@"Relay 브라우저")];
        c.window.delegate=c;
        c.web=[[WKWebView alloc] initWithFrame:NSZeroRect];
        c.web.navigationDelegate=c;
        c.address=[NSTextField textFieldWithString:u.absoluteString];
        c.address.target=c;c.address.action=@selector(go:);
        NSStackView *bar=[NSStackView stackViewWithViews:@[navButton(@"‹",c,@selector(back:)),navButton(@"›",c,@selector(forward:)),navButton(@"새로고침",c,@selector(reload:)),c.address,navButton(@"이동",c,@selector(go:))]];
        NSView *container=c.window.contentView;
        [container addSubview:bar];[container addSubview:c.web];
        bar.translatesAutoresizingMaskIntoConstraints=NO;c.web.translatesAutoresizingMaskIntoConstraints=NO;
        [NSLayoutConstraint activateConstraints:@[[bar.leadingAnchor constraintEqualToAnchor:container.leadingAnchor constant:10],
          [bar.trailingAnchor constraintEqualToAnchor:container.trailingAnchor constant:-10],[bar.topAnchor constraintEqualToAnchor:container.topAnchor constant:7],
          [c.web.topAnchor constraintEqualToAnchor:bar.bottomAnchor constant:7],[c.web.bottomAnchor constraintEqualToAnchor:container.bottomAnchor],
          [c.web.leadingAnchor constraintEqualToAnchor:container.leadingAnchor],[c.web.trailingAnchor constraintEqualToAnchor:container.trailingAnchor]]];
        [browserWindows addObject:c];[c showWindow:nil];[c loadURL:u];
    });
}
char *relay_pick_folder(void) {
    __block char *value=NULL;
    dispatch_sync(dispatch_get_main_queue(), ^{
        NSOpenPanel *panel=[NSOpenPanel openPanel]; panel.canChooseDirectories=YES;panel.canChooseFiles=NO;
        panel.allowsMultipleSelection=NO;panel.prompt=@"프로젝트 열기";
        if ([panel runModal]==NSModalResponseOK) value=strdup(panel.URL.fileSystemRepresentation);
    });
    return value;
}
extern void relay_shutdown(void);
static NSAppearance *relayAppearance(int mode) {
    if (mode == 1) return [NSAppearance appearanceNamed:NSAppearanceNameAqua];
    if (mode == 2) return [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
    return nil;
}
void relay_set_theme(int mode) {
    dispatch_async(dispatch_get_main_queue(), ^{ mainWindow.appearance=relayAppearance(mode); });
}
void relay_window(const char *address, int theme) {
    @autoreleasepool {
        [NSApplication sharedApplication];[NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        [NSApp setAppearance:nil];
        static RelayDelegate *delegate;delegate=[RelayDelegate new];NSApp.delegate=delegate;
        browserWindows=[NSMutableArray new]; homeURL=[NSURL URLWithString:[NSString stringWithUTF8String:address]];
        NSMenu *menu=[NSMenu new];
        NSMenuItem *appItem=[NSMenuItem new];[menu addItem:appItem];appItem.submenu=[NSMenu new];
        [appItem.submenu addItemWithTitle:@"Relay 종료" action:@selector(terminate:) keyEquivalent:@"q"];
        NSMenuItem *edit=[NSMenuItem new];edit.title=@"편집";[menu addItem:edit];edit.submenu=[[NSMenu alloc] initWithTitle:@"편집"];
        for(NSArray *cmd in @[@[@"실행 취소",@"undo:",@"z"],@[@"잘라내기",@"cut:",@"x"],@[@"복사",@"copy:",@"c"],@[@"붙여넣기",@"paste:",@"v"],@[@"전체 선택",@"selectAll:",@"a"]]) {
            [edit.submenu addItemWithTitle:cmd[0] action:NSSelectorFromString(cmd[1]) keyEquivalent:cmd[2]];
        }
        NSMenuItem *windows=[NSMenuItem new];windows.title=@"창";[menu addItem:windows];
        windows.submenu=[[NSMenu alloc] initWithTitle:@"창"];
        [windows.submenu addItemWithTitle:@"창 닫기" action:@selector(performClose:) keyEquivalent:@"w"];
        [NSApp setWindowsMenu:windows.submenu];
        [NSApp setMainMenu:menu];mainWindow=makeWindow(1320,840,@"Relay");mainWindow.minSize=NSMakeSize(740,520);
        mainWindow.appearance=relayAppearance(theme);
        WKWebView *view=[[WKWebView alloc] initWithFrame:mainWindow.contentView.bounds];
        view.autoresizingMask=NSViewWidthSizable|NSViewHeightSizable;view.navigationDelegate=delegate;
        mainWindow.contentView=view;[view loadRequest:[NSURLRequest requestWithURL:homeURL]];
        [[NSNotificationCenter defaultCenter] addObserverForName:NSWindowWillCloseNotification object:mainWindow queue:nil usingBlock:^(NSNotification * __unused n) { [NSApp terminate:nil]; }];
        [[NSNotificationCenter defaultCenter] addObserverForName:NSApplicationWillTerminateNotification object:nil queue:nil usingBlock:^(NSNotification * __unused n) { relay_shutdown(); }];
        [mainWindow makeKeyAndOrderFront:nil];[NSApp activateIgnoringOtherApps:YES];[NSApp run];
    }
}
