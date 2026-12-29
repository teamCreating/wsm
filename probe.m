// A single native control for measuring WSM mouse-down to visible text.
#import <AppKit/AppKit.h>

@interface Probe : NSObject <NSApplicationDelegate>
@property(nonatomic, strong) NSWindow *window;
@property(nonatomic) BOOL state;
@end

@implementation Probe
- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    // Center the content (not the title bar) on the guest display at 1x or 2x.
    NSRect screen = NSScreen.mainScreen.frame;
    NSRect content = NSMakeRect(NSMidX(screen) - 160, NSMidY(screen) - 100, 320, 200);
    self.window = [[NSWindow alloc] initWithContentRect:content
                                            styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable
                                              backing:NSBackingStoreBuffered
                                                defer:NO];
    self.window.title = @"WSM Latency Probe";
    self.window.releasedWhenClosed = NO;
    self.window.appearance = [NSAppearance appearanceNamed:NSAppearanceNameAqua];

    NSButton *button = [NSButton buttonWithTitle:@"false" target:self action:@selector(toggle:)];
    button.frame = NSMakeRect(60, 65, 200, 70);
    button.bezelStyle = NSBezelStyleFlexiblePush;
    button.font = [NSFont systemFontOfSize:30];
    // A press highlight or a shifted title must not trip the host's frame watch.
    button.focusRingType = NSFocusRingTypeNone;
    [(NSButtonCell *)button.cell setHighlightsBy:NSNoCellMask];
    [button sendActionOn:NSEventMaskLeftMouseDown];
    [self.window.contentView addSubview:button];
    [self.window makeKeyAndOrderFront:nil];
    [NSApp activate];
}

- (void)toggle:(NSButton *)sender {
    self.state = !self.state;
    sender.title = self.state ? @"true" : @"false";
}

- (BOOL)applicationShouldTerminateAfterLastWindowClosed:(NSApplication *)sender {
    return YES;
}
@end

int main(void) {
    @autoreleasepool {
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        static Probe *delegate;
        delegate = [Probe new];
        app.delegate = delegate;
        [app run];
    }
    return 0;
}
