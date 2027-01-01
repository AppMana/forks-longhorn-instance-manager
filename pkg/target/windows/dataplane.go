//go:build windows

package windows

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"

	"github.com/Microsoft/go-winio"
	lhLonghorn "github.com/longhorn/go-common-libs/longhorn"
	"github.com/sirupsen/logrus"

	"github.com/longhorn/longhorn-instance-manager/pkg/process"
)

const (
	defaultLhStorPipe = `\\.\pipe\longhorn-lhstor-dataplane`
	dataplaneRPCTimeout = 10 * time.Second
)

type dataplaneRequest struct {
	Op          string `json:"op"`
	Port        uint16 `json:"port,omitempty"`
	ReplicaDir  string `json:"replica_dir,omitempty"`
	VolumeName  string `json:"volume_name,omitempty"`
	SizeBytes   uint64 `json:"size_bytes,omitempty"`
	EngineAddr  string `json:"engine_addr,omitempty"`
	NewEngine   string `json:"new_engine_addr,omitempty"`
}

type dataplaneVolumeStat struct {
	VolumeName string  `json:"volume_name"`
	Attached   bool    `json:"attached"`
	DiskNumber *uint32 `json:"disk_number,omitempty"`
}

type dataplaneResponse struct {
	OK                bool                  `json:"ok"`
	Error             string                `json:"error,omitempty"`
	KernelDriverReady *bool                 `json:"kernel_driver_ready,omitempty"`
	RevisionDelta     *int64                `json:"revision_delta,omitempty"`
	Stats             []dataplaneVolumeStat `json:"stats,omitempty"`
}

type replicaRecord struct {
	port uint16
	dir  string
}

type dataplaneBridge struct {
	pipePath string
}

func newDataplaneBridge(ctx context.Context, onReconnect func()) *dataplaneBridge {
	pipePath := strings.TrimSpace(os.Getenv("LHSTOR_PIPE_PATH"))
	if pipePath == "" {
		pipePath = defaultLhStorPipe
	}
	b := &dataplaneBridge{pipePath: pipePath}
	binPath, driverDir := discoverDataplanePaths()
	if binPath != "" {
		go b.supervise(ctx, binPath, driverDir, onReconnect)
	}
	return b
}

func discoverDataplanePaths() (string, string) {
	if explicit := strings.TrimSpace(os.Getenv("LONGHORN_LHSTOR_BIN")); explicit != "" {
		if _, err := os.Stat(explicit); err == nil {
			dir := strings.TrimSpace(os.Getenv("LHSTOR_DRIVER_DIR"))
			if dir == "" {
				dir = filepath.Join(filepath.Dir(explicit), "lhstor-driver")
			}
			return explicit, dir
		}
		return "", ""
	}
	exe, err := os.Executable()
	if err != nil {
		return "", ""
	}
	baseDir := filepath.Dir(exe)
	candidate := filepath.Join(baseDir, "lh-dataplane-rs.exe")
	if _, err := os.Stat(candidate); err != nil {
		return "", ""
	}
	driverDir := strings.TrimSpace(os.Getenv("LHSTOR_DRIVER_DIR"))
	if driverDir == "" {
		driverDir = filepath.Join(baseDir, "lhstor-driver")
	}
	return candidate, driverDir
}

func (b *dataplaneBridge) supervise(ctx context.Context, binPath, driverDir string, onReconnect func()) {
	for {
		if ctx.Err() != nil {
			return
		}
		// If an external daemon instance is already healthy on the pipe, monitor it.
		if b.ping() == nil {
			if onReconnect != nil {
				onReconnect()
			}
			select {
			case <-ctx.Done():
				return
			case <-time.After(5 * time.Second):
				continue
			}
		}

		cmd := exec.CommandContext(ctx, binPath, "daemon", "--pipe", b.pipePath, "--driver-dir", driverDir)
		cmd.Stdout = os.Stdout
		cmd.Stderr = os.Stderr
		if err := cmd.Start(); err != nil {
			logrus.WithError(err).Warnf("Failed to start lh-dataplane-rs daemon %s", binPath)
			select {
			case <-ctx.Done():
				return
			case <-time.After(3 * time.Second):
				continue
			}
		}

		// Wait up to 15s for the pipe to become ready and replay state.
		go func() {
			deadline := time.Now().Add(15 * time.Second)
			for time.Now().Before(deadline) {
				if ctx.Err() != nil {
					return
				}
				if b.ping() == nil {
					logrus.Infof("Windows LHSTOR Ring-0 + Rust data-plane active on %s", b.pipePath)
					if onReconnect != nil {
						onReconnect()
					}
					return
				}
				time.Sleep(150 * time.Millisecond)
			}
		}()

		err := cmd.Wait()
		if ctx.Err() != nil {
			return
		}
		logrus.WithError(err).Warn("lh-dataplane-rs daemon exited; restarting in 2s")
		select {
		case <-ctx.Done():
			return
		case <-time.After(2 * time.Second):
		}
	}
}

func (b *dataplaneBridge) call(req dataplaneRequest) (*dataplaneResponse, error) {
	if b == nil || b.pipePath == "" {
		return nil, fmt.Errorf("dataplane pipe unconfigured")
	}
	timeout := dataplaneRPCTimeout
	conn, err := winio.DialPipe(b.pipePath, &timeout)
	if err != nil {
		return nil, err
	}
	defer func() { _ = conn.Close() }()
	_ = conn.SetDeadline(time.Now().Add(dataplaneRPCTimeout))

	payload, err := json.Marshal(req)
	if err != nil {
		return nil, err
	}
	payload = append(payload, '\n')
	if _, err := conn.Write(payload); err != nil {
		return nil, err
	}
	line, err := bufio.NewReader(conn).ReadBytes('\n')
	if err != nil {
		return nil, err
	}
	var resp dataplaneResponse
	if err := json.Unmarshal(line, &resp); err != nil {
		return nil, err
	}
	if !resp.OK {
		return &resp, fmt.Errorf("lh-dataplane-rs %s failed: %s", req.Op, resp.Error)
	}
	return &resp, nil
}

func (b *dataplaneBridge) ping() error {
	_, err := b.call(dataplaneRequest{Op: "ping"})
	return err
}

func (b *dataplaneBridge) registerReplica(port uint16, dir string) error {
	_, err := b.call(dataplaneRequest{Op: "register_replica", Port: port, ReplicaDir: dir})
	return err
}

func (b *dataplaneBridge) unregisterReplica(port uint16) error {
	_, err := b.call(dataplaneRequest{Op: "unregister_replica", Port: port})
	return err
}

func (b *dataplaneBridge) registerVolume(volumeName string, sizeBytes uint64, engineAddr string) error {
	_, err := b.call(dataplaneRequest{
		Op:         "register_volume",
		VolumeName: volumeName,
		SizeBytes:  sizeBytes,
		EngineAddr: engineAddr,
	})
	return err
}

func (b *dataplaneBridge) switchEngine(volumeName, newEngineAddr string) error {
	_, err := b.call(dataplaneRequest{
		Op:         "switch_engine",
		VolumeName: volumeName,
		NewEngine:  newEngineAddr,
	})
	return err
}

func (b *dataplaneBridge) unregisterVolume(volumeName string) error {
	_, err := b.call(dataplaneRequest{
		Op:         "unregister_volume",
		VolumeName: volumeName,
	})
	return err
}

func (b *dataplaneBridge) isVolumeAttached(volumeName string) bool {
	if b == nil || volumeName == "" {
		return false
	}
	resp, err := b.call(dataplaneRequest{
		Op:         "query_stats",
		VolumeName: volumeName,
	})
	if err != nil || resp == nil {
		return false
	}
	for _, st := range resp.Stats {
		if st.VolumeName == volumeName && st.Attached {
			return true
		}
	}
	return false
}

func parseReplicaProcess(p *process.Process) (uint16, string, bool) {
	if p == nil || lhLonghorn.IsEngineProcess(p.Name) || p.PortStart <= 0 || p.PortStart > 65535 {
		return 0, "", false
	}
	for i, arg := range p.Args {
		if arg == "replica" && i+1 < len(p.Args) {
			dir := strings.TrimSpace(p.Args[i+1])
			if dir != "" && !strings.HasPrefix(dir, "-") {
				return uint16(p.PortStart), dir, true
			}
		}
	}
	return 0, "", false
}
