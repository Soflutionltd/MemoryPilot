#import <Foundation/Foundation.h>
#import <LocalAuthentication/LocalAuthentication.h>

int mp_approve(const char *reason) {
    @autoreleasepool {
        LAContext *context = [[LAContext alloc] init];
        context.touchIDAuthenticationAllowableReuseDuration = 0;
        LAPolicy policy = LAPolicyDeviceOwnerAuthentication;
        if (![context canEvaluatePolicy:policy error:nil]) return 0;
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        __block BOOL verified = NO;
        [context evaluatePolicy:policy localizedReason:[NSString stringWithUTF8String:reason]
                          reply:^(BOOL success, NSError *error) {
            verified = success && !error;
            dispatch_semaphore_signal(done);
        }];
        long expired = dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 60 * NSEC_PER_SEC));
        [context invalidate];
        return !expired && verified;
    }
}
