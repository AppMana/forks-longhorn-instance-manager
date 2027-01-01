//go:build windows

package windows

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"net"
	"strconv"
	"sync/atomic"
	"testing"
	"time"

	"github.com/Microsoft/go-winio"
	"github.com/gostor/gotgt/pkg/api"
	"github.com/gostor/gotgt/pkg/scsi"
	"github.com/longhorn/longhorn-engine/pkg/dataconn"
	"github.com/longhorn/longhorn-instance-manager/pkg/process"
)

func TestGetAdvertisedPortalUsesPodIP(t *testing.T) {
	portal, err := getAdvertisedPortal("[::]:3260", "172.30.0.30")
	if err != nil {
		t.Fatal(err)
	}
	if portal != "172.30.0.30:3260" {
		t.Fatalf("portal = %q, want %q", portal, "172.30.0.30:3260")
	}
}

func TestGetAdvertisedPortalRejectsWildcardWithoutPodIP(t *testing.T) {
	if _, err := getAdvertisedPortal("[::]:3260", ""); err == nil {
		t.Fatal("expected wildcard listener without POD_IP to be rejected")
	}
}

func TestGetAdvertisedPortalAllowsConcreteListener(t *testing.T) {
	portal, err := getAdvertisedPortal("127.0.0.1:3260", "")
	if err != nil {
		t.Fatal(err)
	}
	if portal != "127.0.0.1:3260" {
		t.Fatalf("portal = %q, want %q", portal, "127.0.0.1:3260")
	}
}

func TestManagerRegistersNullBackingStoreForLUN0(t *testing.T) {
	// gotgt constructs a synthetic LUN 0 for every target. Its null backing
	// store is a plugin registered by package init; without the side-effect
	// import in manager.go, NewLUN0 dereferences a nil backing store and takes
	// down the entire Windows instance-manager process.
	lun := scsi.NewLUN0()
	if lun == nil || lun.Storage == nil {
		t.Fatal("gotgt synthetic LUN 0 has no null backing store")
	}
}

type noopEngineDataServer struct{}

func (noopEngineDataServer) ReadAt(p []byte, _ int64) (int, error)  { return len(p), nil }
func (noopEngineDataServer) WriteAt(p []byte, _ int64) (int, error) { return len(p), nil }
func (noopEngineDataServer) UnmapAt(l uint32, _ int64) (int, error) { return int(l), nil }
func (noopEngineDataServer) PingResponse() error                    { return nil }

func startTestDataEngine(t *testing.T) int32 {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	t.Cleanup(func() { _ = ln.Close() })
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				srv := dataconn.NewServer(c, noopEngineDataServer{})
				_ = srv.Handle()
			}(conn)
		}
	}()
	_, portStr, _ := net.SplitHostPort(ln.Addr().String())
	port, _ := strconv.Atoi(portStr)
	return int32(port) - engineDataPortOffset
}

func TestManagerDeleteAndCreateDoesNotCollideTargetTID(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	mgr, err := NewManager(ctx, "127.0.0.1:0")
	if err != nil {
		t.Fatalf("NewManager: %v", err)
	}
	makeProc := func(name, vol string) *process.Process {
		return &process.Process{
			Name:      name,
			Args:      []string{"controller", vol, "--frontend", "tgt-iscsi", "--size", "1048576"},
			PortStart: startTestDataEngine(t),
		}
	}
	pA := makeProc("vol-a-e-0", "vol-a")
	pB := makeProc("vol-b-e-0", "vol-b")
	pC := makeProc("vol-c-e-0", "vol-c")

	if err := mgr.Started(pA); err != nil {
		t.Fatalf("Started(pA): %v", err)
	}
	if err := mgr.Started(pB); err != nil {
		t.Fatalf("Started(pB): %v", err)
	}
	if err := mgr.Deleted(pA); err != nil {
		t.Fatalf("Deleted(pA): %v", err)
	}
	if err := mgr.Started(pC); err != nil {
		t.Fatalf("Started(pC): %v", err)
	}
	t.Cleanup(func() {
		_ = mgr.Deleted(pB)
		_ = mgr.Deleted(pC)
	})

	targets, err := mgr.driver.SCSI.GetTargetList()
	if err != nil {
		t.Fatalf("GetTargetList: %v", err)
	}
	seenTIDs := map[int]string{}
	for _, tgt := range targets {
		if prev, dup := seenTIDs[tgt.TID]; dup {
			t.Fatalf("duplicate TID %d shared by %s and %s", tgt.TID, prev, tgt.Name)
		}
		seenTIDs[tgt.TID] = tgt.Name
	}
}

func TestManagerClosedBackendReadWriteReturnsCheckConditionNotBusy(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	mgr, err := NewManager(ctx, "127.0.0.1:0")
	if err != nil {
		t.Fatalf("NewManager: %v", err)
	}
	p := &process.Process{
		Name:      "vol-faulted-e-0",
		Args:      []string{"controller", "vol-faulted", "--frontend", "tgt-iscsi", "--size", "1048576"},
		PortStart: startTestDataEngine(t),
	}
	if err := mgr.Started(p); err != nil {
		t.Fatalf("Started: %v", err)
	}
	t.Cleanup(func() { _ = mgr.Deleted(p) })

	// Close the underlying engine backend to simulate all replicas faulting / engine unavailable.
	mgr.targets[p.Name].backend.Close()

	targets, err := mgr.driver.SCSI.GetTargetList()
	if err != nil || len(targets) != 1 {
		t.Fatalf("GetTargetList = %v, %v", targets, err)
	}
	tid := targets[0].TID

	for _, tc := range []struct {
		name string
		cmd  *api.SCSICommand
	}{
		{
			name: "READ_10",
			cmd: &api.SCSICommand{
				OpCode:       byte(api.READ_10),
				Direction:    api.SCSIDataRead,
				SCB:          []byte{byte(api.READ_10), 0, 0, 0, 0, 0, 0, 0, 1, 0},
				InSDBBuffer:  &api.SCSIDataBuffer{Length: 512, Buffer: make([]byte, 512)},
				OutSDBBuffer: &api.SCSIDataBuffer{},
				SenseBuffer:  &api.SenseBuffer{},
			},
		},
		{
			name: "WRITE_10",
			cmd: &api.SCSICommand{
				OpCode:       byte(api.WRITE_10),
				Direction:    api.SCSIDataWrite,
				SCB:          []byte{byte(api.WRITE_10), 0, 0, 0, 0, 0, 0, 0, 1, 0},
				OutSDBBuffer: &api.SCSIDataBuffer{Length: 512, Buffer: make([]byte, 512)},
				SenseBuffer:  &api.SenseBuffer{},
			},
		},
	} {
		if err := mgr.driver.SCSI.AddCommandQueue(tid, tc.cmd); err != nil {
			t.Fatalf("%s AddCommandQueue: %v", tc.name, err)
		}
		if tc.cmd.Result != api.SAMStatCheckCondition.Stat {
			t.Fatalf("%s Result = 0x%02x, want SAM_STAT_CHECK_CONDITION (0x%02x), never SAM_STAT_BUSY (0x08) or GOOD (0x00)", tc.name, tc.cmd.Result, api.SAMStatCheckCondition.Stat)
		}
		if tc.cmd.SenseBuffer == nil || len(tc.cmd.SenseBuffer.Buffer) < 3 || (tc.cmd.SenseBuffer.Buffer[2]&0x0f) != scsi.MEDIUM_ERROR {
			t.Fatalf("%s SenseBuffer = %+v, want MEDIUM_ERROR sense key", tc.name, tc.cmd.SenseBuffer)
		}
	}
}

func TestDialEngineOpensMultipleDataConnections(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	defer ln.Close()

	var accepted atomic.Int32
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			accepted.Add(1)
			go func(c net.Conn) {
				srv := dataconn.NewServer(c, noopEngineDataServer{})
				_ = srv.Handle()
			}(conn)
		}
	}()

	_, portStr, _ := net.SplitHostPort(ln.Addr().String())
	port, _ := strconv.Atoi(portStr)
	backend, err := dialEngine(int32(port))
	if err != nil {
		t.Fatalf("dialEngine: %v", err)
	}
	defer backend.Close()

	if got := int(accepted.Load()); got != engineDataConnections {
		t.Fatalf("dialEngine opened %d connections, want %d", got, engineDataConnections)
	}
}

func TestParseReplicaProcessExtractsPortAndDirectory(t *testing.T) {
	rep := &process.Process{
		Name:      "pvc-123-r-abcdef",
		Args:      []string{"--volume-name", "pvc-123", "replica", `C:\var\lib\longhorn\replicas\pvc-123-abcdef`, "--size", "1073741824"},
		PortStart: 10015,
	}
	port, dir, ok := parseReplicaProcess(rep)
	if !ok || port != 10015 || dir != `C:\var\lib\longhorn\replicas\pvc-123-abcdef` {
		t.Fatalf("parseReplicaProcess(rep) = (%d, %q, %v), want (10015, replicaDir, true)", port, dir, ok)
	}

	eng := &process.Process{
		Name:      "pvc-123-e-abcdef",
		Args:      []string{"controller", "pvc-123", "--frontend", "tgt-iscsi", "--size", "1073741824"},
		PortStart: 10000,
	}
	if _, _, ok := parseReplicaProcess(eng); ok {
		t.Fatal("engine process should not be classified as replica process")
	}
}

func TestManagerRefusesDeleteWhileLHSTORDiskAttached(t *testing.T) {
	pipePath := fmt.Sprintf(`\\.\pipe\lhstor-mgr-test-%d`, time.Now().UnixNano())
	ln, err := winio.ListenPipe(pipePath, nil)
	if err != nil {
		t.Fatalf("ListenPipe: %v", err)
	}
	defer func() { _ = ln.Close() }()

	var attached atomic.Bool
	attached.Store(true)
	var unregisterCalls atomic.Int32

	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer func() { _ = c.Close() }()
				line, err := bufio.NewReader(c).ReadBytes('\n')
				if err != nil {
					return
				}
				var req dataplaneRequest
				_ = json.Unmarshal(line, &req)
				resp := dataplaneResponse{OK: true}
				switch req.Op {
				case "query_stats":
					resp.Stats = []dataplaneVolumeStat{{
						VolumeName: req.VolumeName,
						Attached:   attached.Load(),
					}}
				case "unregister_volume":
					unregisterCalls.Add(1)
				}
				raw, _ := json.Marshal(resp)
				_, _ = c.Write(append(raw, '\n'))
			}(conn)
		}
	}()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	mgr, err := NewManager(ctx, "127.0.0.1:0")
	if err != nil {
		t.Fatalf("NewManager: %v", err)
	}
	mgr.dataplane = &dataplaneBridge{pipePath: pipePath}

	p := &process.Process{
		Name:      "vol-drain-e-0",
		State:     process.StateRunning,
		Args:      []string{"controller", "vol-drain", "--frontend", "tgt-iscsi", "--size", "1048576"},
		PortStart: startTestDataEngine(t),
	}
	if err := mgr.Started(p); err != nil {
		t.Fatalf("Started: %v", err)
	}

	// While LHSTOR virtual disk is still attached (NodeUnstageVolume not finished), Deleted MUST refuse teardown!
	if err := mgr.Deleted(p); err == nil {
		t.Fatal("expected Deleted to refuse engine teardown while LHSTOR virtual disk is still attached")
	}
	if got := unregisterCalls.Load(); got != 0 {
		t.Fatalf("unregister_volume called %d times while disk still attached, want 0", got)
	}

	// Once NodeUnstageVolume flushes cache and detaches the LHSTOR disk, Deleted succeeds cleanly.
	attached.Store(false)
	if err := mgr.Deleted(p); err != nil {
		t.Fatalf("Deleted after LHSTOR detach failed: %v", err)
	}
	if got := unregisterCalls.Load(); got != 1 {
		t.Fatalf("unregister_volume called %d times after detach, want 1", got)
	}
}
