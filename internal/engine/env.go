package engine

import (
	"strconv"
)

// The environment of a run's command (PROTOCOL.md section 17). They live in a file without a
// build constraint, as ChildEnv does, so that the Windows build of the CLI names its variables
// the way every other client does.
const (
	EnvGrantedMem = "CORESLOT_GRANTED_MEM"
	EnvHold       = "CORESLOT_HOLD"
	EnvUnbudgeted = "CORESLOT_UNBUDGETED"
)

// ChildEnv is the CORESLOT_* environment a client gives the command it starts (PROTOCOL.md
// section 17), the one builder of it in this module: CORESLOT_GRANTED_MEM=grantMiB;
// CORESLOT_HOLD=hold when the command inherits the hold named hold, at descriptor 3; and
// CORESLOT_UNBUDGETED=unbudgeted when unbudgeted is not empty. The order and the spelling are
// what commands and tests see, so TestChildEnv pins them byte for byte.
func ChildEnv(grantMiB int64, hold, unbudgeted string) []string {
	env := []string{EnvGrantedMem + "=" + strconv.FormatInt(grantMiB, 10)}
	if hold != "" {
		env = append(env, EnvHold+"="+hold)
	}
	if unbudgeted != "" {
		env = append(env, EnvUnbudgeted+"="+unbudgeted)
	}
	return env
}
