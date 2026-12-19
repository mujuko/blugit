// In-memory stand-ins for the tests in src/platform/macos.rs. Included at the end
// of macos.m in test builds only, and never part of the helper that is shipped.
// Nothing here initializes the radio, publishes a service or removes one.

// The tests select a fixture by name. An unknown name must fail the test, so it
// returns a value that no test expects.
static BOOL Named(const char *fixture, const char *name) { return strcmp(fixture, name) == 0; }

static NSDictionary *SDPNumber(int type, int size, id value) {
    return @{@"DataElementType": @(type), @"DataElementSize": @(size), @"DataElementValue": value};
}

// The record initializer takes decoded numeric attribute keys and SDK elements,
// unlike the publication factory's plist dictionary format.
static NSDictionary *InMemoryAttributes(NSDictionary *definition) {
    NSMutableDictionary *attributes = [NSMutableDictionary new];
    for (NSString *key in definition) {
        unsigned attribute = 0;
        [[NSScanner scannerWithString:key] scanHexInt:&attribute];
        attributes[@(attribute)] = [IOBluetoothSDPDataElement withElementValue:definition[key]];
    }
    return attributes;
}

int blugit_test_reserve_unused_channel(const char *directory, int requested, uint32_t used, int *selected) {
    return ReserveChannel(directory, requested, used, selected);
}

// Exercise the real Dispatch I/O fd flag change without touching Bluetooth.
// The Rust regression test waits for this marker, then delays its first write.
ssize_t blugit_test_dispatch_read(int fd, void *buffer, size_t size) {
    int outputFD = dup(fd);
    if (outputFD < 0) return -1;
    dispatch_queue_t queue = dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0);
    dispatch_io_t channel = dispatch_io_create(DISPATCH_IO_STREAM, outputFD, queue, ^(int error) { (void)error; close(outputFD); });
    if (!channel) { close(outputFD); return -1; }
    dispatch_semaphore_t marker = dispatch_semaphore_create(0);
    __block int writeError = 0;
    dispatch_data_t bytes = dispatch_data_create("!", 1, NULL, DISPATCH_DATA_DESTRUCTOR_DEFAULT);
    dispatch_io_write(channel, 0, bytes, queue, ^(bool done, dispatch_data_t remaining, int error) {
        (void)remaining;
        if (error) writeError = error;
        if (done) dispatch_semaphore_signal(marker);
    });
    ssize_t total = 0;
    if (dispatch_semaphore_wait(marker, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0 || writeError) {
        total = -1;
    } else if (!(fcntl(fd, F_GETFL) & O_NONBLOCK)) {
        // Do not silently pass if this OS did not exercise the actual bug.
        errno = EINVAL;
        total = -1;
    } else {
        while ((size_t)total < size) {
            ssize_t count = ReadWhenReady(fd, (char *)buffer + total, size - (size_t)total);
            if (count < 0) { total = -1; break; }
            if (count == 0) break;
            total += count;
        }
    }
    dispatch_io_close(channel, DISPATCH_IO_STOP);
    return total;
}

// Decode through the SDK to catch a wrong SDP type, width, or NSNumber
// conversion without publishing a service or initializing the radio.
uint64_t blugit_test_sdp_publication_generation(uint32_t *type, uint32_t *count) {
    @autoreleasepool {
        IOBluetoothSDPDataElement *element = [IOBluetoothSDPDataElement withElementValue:ServiceRecord(10, UUIDValue(NSUUID.UUID.UUIDString))[@"0200"]];
        *type = element.getTypeDescriptor;
        *count = (uint32_t)element.getArrayValue.count;
        return ReadPublicationGeneration(element);
    }
}

uint64_t blugit_test_sdp_generation_fixture(const char *fixture) {
    @autoreleasepool {
        id high = SDPUnsigned32(417), low = SDPUnsigned32(UINT32_C(3152440429));
        id narrow = SDPNumber(1, 2, @417), signedPart = SDPNumber(2, 4, @417);
        id value;
        if (Named(fixture, "timestamp")) value = @[high, low]; // 1794153802861 ms, asymmetric halves.
        else if (Named(fixture, "maximum")) value = @[SDPUnsigned32(UINT32_MAX), SDPUnsigned32(UINT32_MAX)];
        else if (Named(fixture, "no-parts")) value = @[];
        else if (Named(fixture, "one-part")) value = @[high];
        else if (Named(fixture, "three-parts")) value = @[high, low, low];
        else if (Named(fixture, "single-uint64")) value = SDPNumber(1, 8, @1794153802861ULL);
        else if (Named(fixture, "narrow-high-part")) value = @[narrow, low];
        else if (Named(fixture, "narrow-low-part")) value = @[high, narrow];
        else if (Named(fixture, "signed-high-part")) value = @[signedPart, low];
        else if (Named(fixture, "signed-low-part")) value = @[high, signedPart];
        else if (Named(fixture, "nested-high-part")) value = @[@[high], low];
        else return 1;
        return ReadPublicationGeneration([IOBluetoothSDPDataElement withElementValue:value]);
    }
}

// The channel, 0 if the list is rejected, or -2 if a rejected list changed the output.
static int ReadChannelFixture(IOBluetoothSDPDataElement *element) {
    BluetoothRFCOMMChannelID channel = 0xfe;
    BOOL valid = ReadRFCOMMChannel(element, &channel);
    return valid ? channel : channel == 0xfe ? 0 : -2;
}

int blugit_test_sdp_channel_fixture(const char *fixture) {
    @autoreleasepool {
        id l2cap = @[[IOBluetoothSDPUUID uuid16:0x0100]];
        id uuid = [IOBluetoothSDPUUID uuid16:0x0003];
        id number = SDPNumber(1, 1, @1);
        // Values that only an explicitly constructed element can hold.
        id raw = nil;
        if (Named(fixture, "fractional-number")) raw = @2.5;
        else if (Named(fixture, "boolean-number")) raw = @YES;
        else if (Named(fixture, "null-number")) raw = NSNull.null;
        if (raw) {
            IOBluetoothSDPDataElement *bad = [IOBluetoothSDPDataElement withType:1 sizeDescriptor:2 size:4 value:raw];
            IOBluetoothSDPDataElement *uuidElement = [IOBluetoothSDPDataElement withElementValue:uuid];
            IOBluetoothSDPDataElement *descriptor = [IOBluetoothSDPDataElement withType:6 sizeDescriptor:5 size:0 value:@[uuidElement, bad]];
            return ReadChannelFixture([IOBluetoothSDPDataElement withType:6 sizeDescriptor:5 size:0 value:@[descriptor]]);
        }
        if (Named(fixture, "no-list")) return ReadChannelFixture(nil);
        id value;
        if (Named(fixture, "uint8")) value = @[l2cap, @[uuid, number]];
        else if (Named(fixture, "uint16")) value = @[l2cap, @[uuid, SDPNumber(1, 2, @13)]];
        else if (Named(fixture, "uint32")) value = @[l2cap, @[uuid, SDPUnsigned32(30)]];
        else if (Named(fixture, "full-length-uuid")) value = @[l2cap, @[[uuid getUUIDWithLength:16], SDPUnsigned32(13)]];
        else if (Named(fixture, "number-instead-of-list")) value = @7;
        else if (Named(fixture, "number-instead-of-protocol")) value = @[@3];
        else if (Named(fixture, "number-instead-of-uuid")) value = @[l2cap, @[@3, number]];
        else if (Named(fixture, "no-protocols")) value = @[];
        else if (Named(fixture, "empty-protocol")) value = @[l2cap, @[]];
        else if (Named(fixture, "only-l2cap")) value = @[l2cap];
        else if (Named(fixture, "another-protocol")) value = @[l2cap, @[[IOBluetoothSDPUUID uuid16:4], number]];
        else if (Named(fixture, "rfcomm-twice")) value = @[l2cap, @[uuid, number], @[uuid, number]];
        else if (Named(fixture, "too-many-protocols")) {
            NSMutableArray *many = [NSMutableArray new];
            for (int i = 0; i < 17; ++i) [many addObject:l2cap];
            [many addObject:@[uuid, number]];
            value = many;
        }
        else if (Named(fixture, "no-number")) value = @[l2cap, @[uuid]];
        else if (Named(fixture, "two-numbers")) value = @[l2cap, @[uuid, number, number]];
        else if (Named(fixture, "text-number")) value = @[l2cap, @[uuid, @"3"]];
        else if (Named(fixture, "signed-number")) value = @[l2cap, @[uuid, SDPNumber(2, 4, @3)]];
        else if (Named(fixture, "uint64")) value = @[l2cap, @[uuid, SDPNumber(1, 8, @3)]];
        else if (Named(fixture, "channel-0")) value = @[l2cap, @[uuid, SDPUnsigned32(0)]];
        else if (Named(fixture, "channel-31")) value = @[l2cap, @[uuid, SDPUnsigned32(31)]];
        else if (Named(fixture, "channel-minus-1")) value = @[l2cap, @[uuid, SDPNumber(1, 4, @(-1))]];
        else if (Named(fixture, "largest-uint32")) value = @[l2cap, @[uuid, SDPUnsigned32(UINT32_MAX)]];
        else return -1;
        return ReadChannelFixture([IOBluetoothSDPDataElement withElementValue:value]);
    }
}

@interface TestPublicationRecord : IOBluetoothSDPServiceRecord
@property(nonatomic) uint32_t removals;
@property(nonatomic, strong) IOBluetoothSDPDataElement *replacementToken;
@end
@implementation TestPublicationRecord
- (IOBluetoothSDPDataElement *)getAttributeDataElement:(BluetoothSDPServiceAttributeID)attribute {
    if (attribute == 0x0201 && self.replacementToken) return self.replacementToken;
    return [super getAttributeDataElement:attribute];
}
- (IOReturn)removeServiceRecord { self.removals += 1; return kIOReturnSuccess; }
@end

// Bit 0: the record was recognized as our own. Bit 1: it was removed. The bits
// from 8 on count how often the SDK was asked to remove it.
uint32_t blugit_test_publication_ownership_fixture(const char *fixture) {
    @autoreleasepool {
        IOBluetoothSDPUUID *token = UUIDValue(@"a5eec324-849f-4a9f-90dc-42767a3e104b");
        IOBluetoothSDPUUID *other = UUIDValue(@"74243fef-d7dd-459b-8b7f-106740c49350");
        NSMutableDictionary *definition = [ServiceRecord(1, token) mutableCopy];
        BOOL missing = NO, replaced = NO;
        if (Named(fixture, "own")) {}
        else if (Named(fixture, "another-token")) definition[@"0201"] = other;
        else if (Named(fixture, "no-token")) [definition removeObjectForKey:@"0201"];
        else if (Named(fixture, "text-token")) definition[@"0201"] = @"a5eec324-849f-4a9f-90dc-42767a3e104b";
        else if (Named(fixture, "nothing-published")) token = nil;
        else if (Named(fixture, "token-replaced-before-removal")) replaced = YES;
        else if (Named(fixture, "another-class")) definition[@"0001"] = @[other];
        else if (Named(fixture, "additional-class")) definition[@"0001"] = @[UUIDValue(ServiceUUID), other];
        else if (Named(fixture, "class-without-list")) definition[@"0001"] = UUIDValue(ServiceUUID);
        else if (Named(fixture, "another-channel")) definition[@"0004"] = ServiceRecord(2, token)[@"0004"];
        else if (Named(fixture, "channel-0")) definition[@"0004"] = ServiceRecord(0, token)[@"0004"];
        else if (Named(fixture, "no-channel")) definition[@"0004"] = @[@[[IOBluetoothSDPUUID uuid16:0x0100]], @[[IOBluetoothSDPUUID uuid16:3]]];
        else if (Named(fixture, "no-protocols")) [definition removeObjectForKey:@"0004"];
        else if (Named(fixture, "no-record")) missing = YES;
        else return UINT32_MAX;
        TestPublicationRecord *record = missing ? nil : [[TestPublicationRecord alloc] initWithServiceDictionary:InMemoryAttributes(definition) device:nil];
        BOOL matches = RecordMatchesPublication(record, token, 1);
        if (replaced) record.replacementToken = [IOBluetoothSDPDataElement withElementValue:other];
        BOOL removed = RemoveOwnedPublication(record, token, 1);
        return (matches ? 1 : 0) | (removed ? 2 : 0) | (record.removals << 8);
    }
}

int blugit_test_notification_filter(int complete, int own, int existing, int expected, int actual, int incoming) {
    return AcceptNotification(complete != 0, own != 0, existing != 0, expected, actual, incoming != 0);
}

static IOBluetoothSDPServiceRecord *InMemoryRecord(NSDictionary *definition) {
    return [[IOBluetoothSDPServiceRecord alloc] initWithServiceDictionary:InMemoryAttributes(definition) device:nil];
}

static NSDictionary *RecordWithProtocols(id protocols) {
    return @{@1: InMemoryRecord(@{@"0004": protocols})};
}

@interface FakeLocalServiceManager : NSObject
+ (id)sharedDeviceManager;
- (id)getLocalServices;
@end
@implementation FakeLocalServiceManager
+ (id)sharedDeviceManager { return [self new]; }
- (id)getLocalServices { return @{}; }
@end

@interface FakeWrongManager : FakeLocalServiceManager @end
@implementation FakeWrongManager
+ (id)sharedDeviceManager { return [NSObject new]; }
@end
@interface FakeNilManager : FakeLocalServiceManager @end
@implementation FakeNilManager
+ (id)sharedDeviceManager { return nil; }
@end
@interface FakeThrowingManager : FakeLocalServiceManager @end
@implementation FakeThrowingManager
+ (id)sharedDeviceManager { [NSException raise:@"Fixture" format:@"read failed"]; return nil; }
@end
@interface FakeThrowingServices : FakeLocalServiceManager @end
@implementation FakeThrowingServices
- (id)getLocalServices { [NSException raise:@"Fixture" format:@"read failed"]; return nil; }
@end
@interface FakeWrongCollection : FakeLocalServiceManager @end
@implementation FakeWrongCollection
- (id)getLocalServices { return @[]; }
@end
@interface FakeNilCollection : FakeLocalServiceManager @end
@implementation FakeNilCollection
- (id)getLocalServices { return nil; }
@end
@interface FakeMissingServices : NSObject
+ (id)sharedDeviceManager;
@end
@implementation FakeMissingServices
+ (id)sharedDeviceManager { return [self new]; }
@end
@interface FakeWrongSharedSignature : NSObject
+ (uint64_t)sharedDeviceManager;
@end
@implementation FakeWrongSharedSignature
+ (uint64_t)sharedDeviceManager { return 0; }
@end
@interface FakeWrongServicesSignature : NSObject
+ (id)sharedDeviceManager;
- (uint64_t)getLocalServices;
@end
@implementation FakeWrongServicesSignature
+ (id)sharedDeviceManager { return [self new]; }
- (uint64_t)getLocalServices { return 0; }
@end

@interface FakeRemoteRecord : IOBluetoothSDPServiceRecord @end
@implementation FakeRemoteRecord
- (IOBluetoothDevice *)device { return (IOBluetoothDevice *)NSNull.null; }
@end
@interface FakeThrowingRecord : IOBluetoothSDPServiceRecord @end
@implementation FakeThrowingRecord
- (IOBluetoothSDPDataElement *)getAttributeDataElement:(BluetoothSDPServiceAttributeID)attribute {
    (void)attribute;
    [NSException raise:@"Fixture" format:@"read failed"]; return nil;
}
@end

static Class FakeManagerClass(const char *fixture) {
    if (Named(fixture, "no-services")) return FakeLocalServiceManager.class;
    if (Named(fixture, "no-manager-getter")) return NSObject.class;
    if (Named(fixture, "manager-getter-returns-integer")) return FakeWrongSharedSignature.class;
    if (Named(fixture, "manager-getter-throws")) return FakeThrowingManager.class;
    if (Named(fixture, "manager-of-another-class")) return FakeWrongManager.class;
    if (Named(fixture, "nil-manager")) return FakeNilManager.class;
    if (Named(fixture, "no-services-getter")) return FakeMissingServices.class;
    if (Named(fixture, "services-getter-returns-integer")) return FakeWrongServicesSignature.class;
    if (Named(fixture, "services-getter-throws")) return FakeThrowingServices.class;
    if (Named(fixture, "services-getter-returns-array")) return FakeWrongCollection.class;
    if (Named(fixture, "nil-services")) return FakeNilCollection.class;
    return Nil;
}

static id FakeServices(const char *fixture) {
    IOBluetoothSDPUUID *token = UUIDValue(@"3199a220-1f9e-4f15-9d97-5f7d6b801330");
    id rfcomm = [IOBluetoothSDPUUID uuid16:3];
    // Exact structures read back from our earlier zero/omit probes: no usable
    // port, not an unknown malformed record.
    id l2cap32 = @[[IOBluetoothSDPUUID uuid32:0x0100]], rfcomm32 = [IOBluetoothSDPUUID uuid32:3];
    if (Named(fixture, "1024-records") || Named(fixture, "1025-records")) {
        NSMutableDictionary *many = [NSMutableDictionary new];
        id record = InMemoryRecord(@{});
        for (int i = 0; i < atoi(fixture); ++i) many[@(i)] = record;
        return many;
    }
    if (Named(fixture, "array-of-records")) return @[@1];
    if (Named(fixture, "null-record")) return @{@1: NSNull.null};
    if (Named(fixture, "remote-record")) return @{@1: [[FakeRemoteRecord alloc] initWithServiceDictionary:@{} device:nil]};
    if (Named(fixture, "throwing-record")) return @{@1: [[FakeThrowingRecord alloc] initWithServiceDictionary:@{} device:nil]};
    if (Named(fixture, "empty-record")) return @{@1: InMemoryRecord(@{})};
    if (Named(fixture, "channels-1-3-13")) {
        NSMutableDictionary *foreign = [ServiceRecord(3, token) mutableCopy];
        // Another service class is only an in-memory SDK object, never
        // published. Its number must be avoided as well.
        foreign[@"0001"] = @[token];
        return @{@1: InMemoryRecord(ServiceRecord(1, token)),
                 @2: InMemoryRecord(ServiceRecord(13, token)),
                 @3: InMemoryRecord(foreign),
                 @4: InMemoryRecord(@{@"0001": @[token]}),
                 @5: InMemoryRecord(@{@"0004": @[@[[IOBluetoothSDPUUID uuid16:0x0100]]]}),
                 @6: InMemoryRecord(ServiceRecord(13, token))};
    }
    if (Named(fixture, "channel-13-and-unusable")) {
        return @{@1: InMemoryRecord(ServiceRecord(0, token)),
                 @2: InMemoryRecord(@{@"0004": @[l2cap32, @[rfcomm32]]}),
                 @3: InMemoryRecord(ServiceRecord(13, token))};
    }
    if (Named(fixture, "channel-3-and-invalid")) {
        return @{@1: InMemoryRecord(ServiceRecord(3, token)), @2: InMemoryRecord(ServiceRecord(31, token))};
    }
    if (Named(fixture, "no-channel")) return RecordWithProtocols(@[l2cap32, @[rfcomm32]]);
    if (Named(fixture, "no-channel-and-channel-1")) return RecordWithProtocols(@[@[rfcomm], @[rfcomm, SDPUnsigned32(1)]]);
    if (Named(fixture, "channel-0")) return @{@1: InMemoryRecord(ServiceRecord(0, token))};
    if (Named(fixture, "channel-0-as-uint32")) return RecordWithProtocols(@[l2cap32, @[rfcomm32, SDPUnsigned32(0)]]);
    if (Named(fixture, "channel-0-as-uint64")) return RecordWithProtocols(@[@[rfcomm, SDPNumber(1, 8, @0)]]);
    if (Named(fixture, "channel-0-as-signed-number")) return RecordWithProtocols(@[@[rfcomm, SDPNumber(2, 4, @0)]]);
    if (Named(fixture, "channel-0-as-text")) return RecordWithProtocols(@[@[rfcomm, @"0"]]);
    if (Named(fixture, "channel-0-twice")) return RecordWithProtocols(@[@[rfcomm, SDPUnsigned32(0)], @[rfcomm, SDPUnsigned32(0)]]);
    if (Named(fixture, "channel-minus-1")) return @{@1: InMemoryRecord(ServiceRecord(-1, token))};
    if (Named(fixture, "channel-31")) return @{@1: InMemoryRecord(ServiceRecord(31, token))};
    if (Named(fixture, "number-instead-of-protocols")) return RecordWithProtocols(@3);
    return nil;
}

int blugit_test_local_services_fixture(const char *fixture, uint32_t *used) {
    @autoreleasepool {
        if (Named(fixture, "no-manager-class")) return UsedChannelsFromManager(Nil, used);
        Class managerClass = FakeManagerClass(fixture);
        if (managerClass) return UsedChannelsFromManager(managerClass, used);
        @try {
            id services = FakeServices(fixture);
            return services ? (int)ChannelsFromLocalServices(services, used) : -1;
        } @catch (NSException *exception) {
            (void)exception;
            return LocalServicesException;
        }
    }
}

// NULL stands for a method without a signature.
int blugit_test_local_getter_signature(const char *encoding) {
    @autoreleasepool {
        return ValidLocalGetterSignature(encoding ? [NSMethodSignature signatureWithObjCTypes:encoding] : nil);
    }
}
