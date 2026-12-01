package rebar

// #include "rebar_ffi.h"
import "C"
import "unsafe"

// Pid identifies a process within a Rebar runtime.
type Pid struct {
	NodeID  uint64
	LocalID uint64
}

func pidFromC(cp C.rebar_pid_t) Pid {
	return Pid{NodeID: uint64(cp.node_id), LocalID: uint64(cp.local_id)}
}

func pidToC(p Pid) C.rebar_pid_t {
	return C.rebar_pid_t{node_id: C.uint64_t(p.NodeID), local_id: C.uint64_t(p.LocalID)}
}

// Msg wraps a byte slice for sending to processes.
// Messages are automatically freed when no longer referenced.
type Msg struct {
	data []byte
}

// NewMsg creates a message from a byte slice.
func NewMsg(data []byte) *Msg {
	return &Msg{data: append([]byte(nil), data...)}
}

// Data returns the message payload.
func (m *Msg) Data() []byte {
	return m.data
}

// bytesPtr returns a C view of data's backing array for the duration of a
// call, or nil for an empty slice. The C side copies what it needs.
func bytesPtr(data []byte) *C.uint8_t {
	if len(data) == 0 {
		return nil
	}
	return (*C.uint8_t)(unsafe.Pointer(&data[0]))
}
