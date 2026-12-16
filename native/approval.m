#import <AppKit/AppKit.h>
#import <LocalAuthentication/LocalAuthentication.h>
#import <LocalAuthenticationEmbeddedUI/LocalAuthenticationEmbeddedUI.h>

@interface MPApproval : NSObject
@property(strong) LAContext *context;
@property(copy) NSString *reason;
@property(strong) NSPanel *panel;
@property(strong) NSTextField *hint;
@property BOOL french;
@property BOOL finished;
@property BOOL accepted;
@end

@implementation MPApproval
- (void)finish:(BOOL)success {
    if (self.finished) return;
    self.finished = YES;
    self.accepted = success;
    [self.context invalidate];
    [self.panel orderOut:nil];
    [NSApp stop:nil];
    [NSApp postEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint
        modifierFlags:0 timestamp:0 windowNumber:0 context:nil subtype:0 data1:0 data2:0] atStart:NO];
}
- (void)cancel:(id)sender { [self finish:NO]; }
- (void)authenticate:(BOOL)password {
    LAContext *active = self.context;
    LAPolicy policy = password ? LAPolicyDeviceOwnerAuthentication : LAPolicyDeviceOwnerAuthenticationWithBiometrics;
    if (![active canEvaluatePolicy:policy error:nil]) {
        if (password) [self finish:NO];
        else self.hint.stringValue = self.french ? @"Touch ID indisponible" : @"Touch ID unavailable";
        return;
    }
    active.touchIDAuthenticationAllowableReuseDuration = 0;
    active.localizedFallbackTitle = @"";
    [active evaluatePolicy:policy localizedReason:[@"MemoryPilot: " stringByAppendingString:self.reason]
                    reply:^(BOOL success, NSError *error) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (self.context == active) [self finish:success && !error];
        });
    }];
}
- (void)password:(NSButton *)sender {
    sender.enabled = NO;
    [self.context invalidate];
    self.context = [LAContext new];
    [self authenticate:YES];
}
- (NSTextField *)label:(NSString *)value size:(CGFloat)size weight:(CGFloat)weight {
    NSTextField *label = [NSTextField wrappingLabelWithString:value];
    label.alignment = NSTextAlignmentCenter;
    label.font = [NSFont systemFontOfSize:size weight:weight];
    label.preferredMaxLayoutWidth = 340;
    [label.widthAnchor constraintEqualToConstant:340].active = YES;
    return label;
}
- (void)show {
    self.panel = [[NSPanel alloc] initWithContentRect:NSMakeRect(0,0,400,320)
        styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskFullSizeContentView
        backing:NSBackingStoreBuffered defer:NO];
    self.panel.title = @"MemoryPilot";
    self.panel.titleVisibility = NSWindowTitleHidden;
    self.panel.titlebarAppearsTransparent = YES;
    self.panel.hidesOnDeactivate = NO;
    self.panel.movableByWindowBackground = YES;
    self.panel.level = NSFloatingWindowLevel;
    self.panel.collectionBehavior = NSWindowCollectionBehaviorMoveToActiveSpace | NSWindowCollectionBehaviorFullScreenAuxiliary;
    self.context = [LAContext new];
    NSStackView *stack = [NSStackView new];
    stack.orientation = NSUserInterfaceLayoutOrientationVertical;
    stack.alignment = NSLayoutAttributeCenterX;
    stack.spacing = 12;
    [stack addArrangedSubview:[self label:@"MemoryPilot" size:15 weight:NSFontWeightSemibold]];
    BOOL embedded = NO;
    if (@available(macOS 12.0, *)) {
        if ([self.context canEvaluatePolicy:LAPolicyDeviceOwnerAuthenticationWithBiometrics error:nil]) {
            LAAuthenticationView *touch = [[LAAuthenticationView alloc] initWithContext:self.context controlSize:NSControlSizeLarge];
            [stack addArrangedSubview:touch];
            embedded = YES;
        }
    }
    [stack addArrangedSubview:[self label:self.reason size:18 weight:NSFontWeightSemibold]];
    NSString *instruction = embedded ? (self.french ? @"Pose ton doigt sur Touch ID" : @"Rest your finger on Touch ID")
                                     : (self.french ? @"Touch ID indisponible" : @"Touch ID unavailable");
    self.hint = [self label:instruction size:14 weight:NSFontWeightRegular];
    self.hint.textColor = NSColor.secondaryLabelColor;
    [stack addArrangedSubview:self.hint];
    NSButton *fallback = [NSButton buttonWithTitle:self.french ? @"Autres options macOS…" : @"More macOS options…"
        target:self action:@selector(password:)];
    NSButton *cancel = [NSButton buttonWithTitle:self.french ? @"Annuler" : @"Cancel" target:self action:@selector(cancel:)];
    cancel.keyEquivalent = @"\033";
    [stack addArrangedSubview:fallback];
    [stack addArrangedSubview:cancel];
    for (NSButton *button in @[fallback, cancel]) {
        button.controlSize = NSControlSizeLarge;
        [button.widthAnchor constraintEqualToConstant:300].active = YES;
    }
    stack.translatesAutoresizingMaskIntoConstraints = NO;
    NSView *body = self.panel.contentView;
    [body addSubview:stack];
    [stack.centerXAnchor constraintEqualToAnchor:body.centerXAnchor].active = YES;
    [stack.centerYAnchor constraintEqualToAnchor:body.centerYAnchor].active = YES;
    [self.panel setContentSize:NSMakeSize(400, MAX(320, stack.fittingSize.height + 56))];
    [self.panel center];
    [NSApp activateIgnoringOtherApps:YES];
    [self.panel makeKeyAndOrderFront:nil];
    if (embedded) [self authenticate:NO];
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 60 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
        [self finish:NO];
    });
}
@end

int mp_approve(const char *reason, int french) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
        MPApproval *dialog = [MPApproval new];
        dialog.reason = [NSString stringWithUTF8String:reason];
        dialog.french = french != 0;
        dispatch_async(dispatch_get_main_queue(), ^{ [dialog show]; });
        [NSApp run];
        return dialog.accepted;
    }
}
