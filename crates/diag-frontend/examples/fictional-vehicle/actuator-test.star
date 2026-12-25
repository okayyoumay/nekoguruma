# The engine controller's actuator test (README 11): opens the extended session, unlocks
# security level 1, drives the cooling fan (IO control DID 1100) for three seconds and returns
# it to the engine controller, then runs the purge valve test (routine 0210). It is attached to
# the engine controller only.
#
# The seed is turned into the key in raw 0x27 requests, as `write-coding.star` does (ADR-259).
# The gateway's authentication is not a step of the procedure.
#
# The control of the fan and the run of the routine are each one uninterruptible section, so a
# cancel is held until the fan is back with the engine controller and the routine is over, and
# every failure the procedure handles returns the control or stops the routine before it fails.
# When the engine controller refuses that, the default session ends both (README 6.3).

KEY_MASK = 0x5A5A5A5A
SEED_LENGTH = 6  # the positive response: SID, the level and the four-byte seed
FAN_DUTY = 80  # percent
BOTH_FIELDS = 0xC0  # the enable mask of dutyCycle and relay
TEST_SECONDS = 5
RESULTS_LENGTH = 5  # the positive response: SID, the sub-function, the identifier and the state
RUNNING = 0x01
COMPLETED = 0x02
POLLS = 20

def end_in_default_session():
    diag.request(0x10, {"sub": 0x01})

def return_fan():
    returned = diag.request(0x2F, {"did": 0x1100, "control": 0x00, "mask": BOTH_FIELDS})
    if not returned["ok"]:
        end_in_default_session()
    return returned["ok"]

# @section uninterruptible expected=4000
def fan_test():
    taken = diag.request(0x2F, {"did": 0x1100, "control": 0x03, "dutyCycle": FAN_DUTY, "relay": 1, "mask": BOTH_FIELDS})
    if not taken["ok"]:
        return_fan()
        diag.fail("FAN_ADJUST", "the engine controller refused control of the cooling fan")
    diag.wait(3000)
    if not return_fan():
        diag.fail("FAN_RETURN", "the cooling fan was not returned to the engine controller")

def stop_purge():
    if not diag.routine(0x0210, 0x02, {})["ok"]:
        end_in_default_session()

# @section uninterruptible expected=12000
def purge_test():
    started = diag.routine(0x0210, 0x01, {"durationSeconds": TEST_SECONDS})
    if not started["ok"]:
        stop_purge()
        diag.fail("PURGE_START", "the purge valve test did not start")
    for attempt in range(POLLS):
        results = diag.routine(0x0210, 0x03, {})
        if not results["ok"] or len(results["raw"]) != RESULTS_LENGTH:
            stop_purge()
            diag.fail("PURGE_RESULTS", "the results of the purge valve test could not be read")
        state = results["fields"]["state"]
        if state == COMPLETED:
            diag.log(1, "purge valve test completed")
            return
        if state != RUNNING:
            stop_purge()
            diag.fail("PURGE_ABORTED", "the purge valve test did not complete")
        if attempt + 1 < POLLS:
            diag.wait(500)
    stop_purge()
    diag.fail("PURGE_TIMEOUT", "the purge valve test was still running after the last poll")

# @actuatorTest
def main():
    session = diag.request(0x10, {"sub": 0x03})
    if not session["ok"]:
        diag.fail("SESSION", "the extended session was refused")
    seed = diag.request(0x27, {"sub": 0x01})
    if not seed["ok"] or len(seed["raw"]) != SEED_LENGTH:
        diag.fail("SECURITY", "the seed request was refused or its answer is not a seed")
    value = seed["fields"]["seed"]
    if value != 0:
        key = diag.request(0x27, {"sub": 0x02, "key": value ^ KEY_MASK})
        if not key["ok"]:
            diag.fail("SECURITY", "the key was refused")
    fan_test()
    purge_test()
