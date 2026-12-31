package iscsit

import (
	"fmt"
	"sort"
	"sync"

	"github.com/gostor/gotgt/pkg/api"
	"github.com/gostor/gotgt/pkg/scsi"
	"github.com/gostor/gotgt/pkg/util"
	log "github.com/sirupsen/logrus"
)

const maxConcurrentSCSICommands = 64

func serialLt(a, b uint32) bool { return a != b && int32(a-b) < 0 }
func serialGt(a, b uint32) bool { return a != b && int32(a-b) > 0 }

func (s *ISCSITargetDriver) sessionCmdWindow(sess *ISCSISession) (uint32, uint32) {
	if sess == nil {
		return 0, 0
	}
	sess.PendingTasksMutex.RLock()
	exp := sess.ExpCmdSN
	max := exp + sess.MaxQueueCommand
	sess.PendingTasksMutex.RUnlock()
	return exp, max
}

func (s *ISCSITargetDriver) advanceSessionCmdSN(sess *ISCSISession, cmd *ISCSICommand) bool {
	if sess == nil || cmd.Immediate {
		return true
	}
	sess.PendingTasksMutex.Lock()
	defer sess.PendingTasksMutex.Unlock()
	if cmd.CmdSN == sess.ExpCmdSN {
		sess.ExpCmdSN++
		return true
	}
	return false
}

func (s *ISCSITargetDriver) readFullFeaturePDU(conn *iscsiConnection, hdigest, ddigest uint) (*ISCSICommand, error) {
	bhs := getBuffer()
	defer putBuffer(bhs)

	n, err := conn.readData(bhs)
	if err != nil {
		return nil, err
	}
	if n != BHS_SIZE {
		return nil, fmt.Errorf("short BHS read: %d", n)
	}
	cmd, err := parseHeader(bhs)
	if err != nil {
		return nil, err
	}
	if cmd.AHSLen > 0 {
		ahs := make([]byte, cmd.AHSLen)
		if _, err := conn.readData(ahs); err != nil {
			return nil, err
		}
	}
	if hdigest != 0 {
		var digest [4]byte
		if _, err := conn.readData(digest[:]); err != nil {
			return nil, err
		}
	}
	if cmd.DataLen > 0 {
		dl := ((cmd.DataLen + DataPadding - 1) / DataPadding) * DataPadding
		cmd.RawData = make([]byte, dl)
		if _, err := conn.readData(cmd.RawData); err != nil {
			return nil, err
		}
		if ddigest != 0 {
			var digest [4]byte
			if _, err := conn.readData(digest[:]); err != nil {
				return nil, err
			}
		}
	}
	return cmd, nil
}

func (s *ISCSITargetDriver) scsiFullFeatureLoop(conn *iscsiConnection) {
	var (
		inflight     sync.WaitGroup
		sem          = make(chan struct{}, maxConcurrentSCSICommands)
		deferredCmds []*ISCSICommand
	)

	defer func() {
		inflight.Wait()
		conn.state = CONN_STATE_CLOSE
		log.Warningf("iscsi connection[%d] closed", conn.cid)
		s.removeConnectionFromSession(conn)
		conn.txMu.Lock()
		conn.close()
		conn.txMu.Unlock()
		s.clearHostIP(conn)
	}()

	hdigest := conn.loginParam.sessionParam[ISCSI_PARAM_HDRDGST_EN].Value & DIGEST_CRC32C
	ddigest := conn.loginParam.sessionParam[ISCSI_PARAM_DATADGST_EN].Value & DIGEST_CRC32C
	sess := conn.session

	for {
		cmd, err := s.readFullFeaturePDU(conn, hdigest, ddigest)
		if err != nil {
			return
		}

		// Data-Out and SNACK do not carry CmdSN; all other initiator PDUs with Immediate=false
		// are ordered by CmdSN per RFC 7143 Section 10.4.1.
		if cmd.OpCode != OpSCSIOut && cmd.OpCode != OpSNACKReq && !cmd.Immediate && sess != nil {
			exp, _ := s.sessionCmdWindow(sess)
			if serialLt(cmd.CmdSN, exp) {
				log.Warnf("ignoring duplicate/stale CmdSN=%d < ExpCmdSN=%d (op=0x%x)", cmd.CmdSN, exp, cmd.OpCode)
				continue
			}
			if serialGt(cmd.CmdSN, exp) {
				deferredCmds = append(deferredCmds, cmd)
				sort.Slice(deferredCmds, func(i, j int) bool {
					return serialLt(deferredCmds[i].CmdSN, deferredCmds[j].CmdSN)
				})
				continue
			}
		}

		done, err := s.handleFullFeaturePDU(conn, cmd, sem, &inflight)
		if err != nil || done {
			if err != nil {
				log.Errorf("iSCSI full-feature PDU handling failed: %v", err)
			}
			return
		}

		for len(deferredCmds) > 0 {
			exp, _ := s.sessionCmdWindow(sess)
			next := deferredCmds[0]
			if serialLt(next.CmdSN, exp) {
				deferredCmds = deferredCmds[1:]
				continue
			}
			if next.CmdSN != exp {
				break
			}
			deferredCmds = deferredCmds[1:]
			done, err = s.handleFullFeaturePDU(conn, next, sem, &inflight)
			if err != nil || done {
				if err != nil {
					log.Errorf("iSCSI deferred PDU handling failed: %v", err)
				}
				return
			}
		}
	}
}

func (s *ISCSITargetDriver) handleFullFeaturePDU(
	conn *iscsiConnection,
	req *ISCSICommand,
	sem chan struct{},
	inflight *sync.WaitGroup,
) (bool, error) {
	sess := conn.session

	switch req.OpCode {
	case OpSCSICmd:
		s.advanceSessionCmdSN(sess, req)
		scmd := &api.SCSICommand{
			ITNexusID:       sess.ITNexus.ID,
			SCB:             req.CDB,
			SCBLength:       len(req.CDB),
			Lun:             req.LUN,
			Tag:             uint64(req.TaskTag),
			RelTargetPortID: sess.TPGT,
			OpCode:          req.SCSIOpCode,
		}
		if req.Read {
			if req.Write {
				scmd.Direction = api.SCSIDataBidirection
			} else {
				scmd.Direction = api.SCSIDataRead
			}
		} else if req.Write {
			scmd.Direction = api.SCSIDataWrite
		}

		task := &iscsiTask{conn: conn, cmd: req, tag: req.TaskTag, scmd: scmd}
		if scmd.Direction == api.SCSIDataBidirection {
			scmd.Result = api.SAMStatCheckCondition.Stat
			scsi.BuildSenseData(scmd, scsi.ILLEGAL_REQUEST, scsi.NO_ADDITIONAL_SENSE)
			return false, s.writeFullFeatureResponse(conn, buildSCSIResponsePDU(req, scmd, OpSCSIResp))
		}

		if req.Write {
			task.r2tCount = int(req.ExpectedDataLen) - req.DataLen
			task.expectedDataLength = int64(req.ExpectedDataLen)
			if !req.Final {
				task.unsolCount = 1
			}
			blen := int(req.ExpectedDataLen)
			if blen == 0 {
				blen = req.DataLen
			}
			scmd.OutSDBBuffer = &api.SCSIDataBuffer{
				Length: uint32(blen),
				Buffer: make([]byte, blen),
			}
			if sess.SessionParam[ISCSI_PARAM_IMM_DATA_EN].Value == 1 && req.DataLen > 0 {
				if req.DataLen > len(scmd.OutSDBBuffer.Buffer) {
					return false, fmt.Errorf("immediate data length %d exceeds expected length %d", req.DataLen, len(scmd.OutSDBBuffer.Buffer))
				}
				copy(scmd.OutSDBBuffer.Buffer[:req.DataLen], req.RawData[:req.DataLen])
				task.offset = req.DataLen
			}
			if task.r2tCount > 0 {
				task.state = taskPending
				sess.PendingTasksMutex.Lock()
				sess.PendingTasks.Push(task)
				sess.PendingTasksMutex.Unlock()
				if sess.SessionParam[ISCSI_PARAM_INITIAL_R2T_EN].Value == 1 || req.Final {
					return false, s.sendFullFeatureR2T(conn, task)
				}
				return false, nil
			}
		} else {
			scmd.InSDBBuffer = &api.SCSIDataBuffer{
				Length: uint32(req.ExpectedDataLen),
				Buffer: make([]byte, int(req.ExpectedDataLen)),
			}
		}

		task.offset = 0
		s.dispatchSCSITask(conn, task, sem, inflight)
		return false, nil

	case OpSCSIOut:
		sess.PendingTasksMutex.RLock()
		task := sess.PendingTasks.GetByTag(req.TaskTag)
		sess.PendingTasksMutex.RUnlock()
		if task == nil {
			return false, fmt.Errorf("cannot find iSCSI write task with tag[0x%x]", req.TaskTag)
		}
		writeOff := int(req.BufferOffset)
		if writeOff == 0 && task.offset > 0 {
			writeOff = task.offset
		}
		if writeOff < 0 || writeOff+req.DataLen > len(task.scmd.OutSDBBuffer.Buffer) {
			return false, fmt.Errorf("Data-Out range [%d, %d) exceeds write buffer %d", writeOff, writeOff+req.DataLen, len(task.scmd.OutSDBBuffer.Buffer))
		}
		copy(task.scmd.OutSDBBuffer.Buffer[writeOff:writeOff+req.DataLen], req.RawData[:req.DataLen])
		task.offset += req.DataLen
		task.r2tCount -= req.DataLen
		if !req.Final {
			return false, nil
		}
		if task.r2tCount > 0 {
			if task.unsolCount == 0 {
				task.r2tSN++
			} else {
				task.r2tSN = 0
				task.unsolCount = 0
			}
			return false, s.sendFullFeatureR2T(conn, task)
		}
		sess.PendingTasksMutex.Lock()
		sess.PendingTasks.RemoveByTag(req.TaskTag)
		sess.PendingTasksMutex.Unlock()
		task.offset = 0
		s.dispatchSCSITask(conn, task, sem, inflight)
		return false, nil

	case OpNoopOut:
		s.advanceSessionCmdSN(sess, req)
		var echoData []byte
		if req.DataLen > 0 && req.DataLen <= len(req.RawData) {
			echoData = req.RawData[:req.DataLen]
		}
		resp := &ISCSICommand{
			OpCode:    OpNoopIn,
			Final:     true,
			NSG:       FullFeaturePhase,
			TaskTag:   req.TaskTag,
			StartTime: req.StartTime,
			RawData:   echoData,
		}
		return false, s.writeFullFeatureResponse(conn, resp)

	case OpSCSITaskReq:
		inflight.Wait()
		s.advanceSessionCmdSN(sess, req)
		var tmfResult byte
		switch req.TaskFunc {
		case ISCSI_TM_FUNC_ABORT_TASK:
			sess.PendingTasksMutex.Lock()
			stask := sess.PendingTasks.RemoveByTag(req.ReferencedTaskTag)
			sess.PendingTasksMutex.Unlock()
			if stask == nil {
				tmfResult = ISCSI_TMF_RSP_NO_TASK
			} else {
				aborted := &api.SCSICommand{Result: api.SAM_STAT_TASK_ABORTED}
				_ = s.writeFullFeatureResponse(conn, buildSCSIResponsePDU(stask.cmd, aborted, OpSCSIResp))
				tmfResult = ISCSI_TMF_RSP_COMPLETE
			}
		case ISCSI_TM_FUNC_ABORT_TASK_SET, ISCSI_TM_FUNC_LOGICAL_UNIT_RESET:
			tmfResult = ISCSI_TMF_RSP_COMPLETE
		case ISCSI_TM_FUNC_CLEAR_ACA, ISCSI_TM_FUNC_CLEAR_TASK_SET,
			ISCSI_TM_FUNC_TARGET_WARM_RESET, ISCSI_TM_FUNC_TARGET_COLD_RESET, ISCSI_TM_FUNC_TASK_REASSIGN:
			tmfResult = ISCSI_TMF_RSP_NOT_SUPPORTED
		default:
			tmfResult = ISCSI_TMF_RSP_REJECTED
		}
		resp := &ISCSICommand{
			OpCode:                  OpSCSITaskResp,
			Final:                   true,
			NSG:                     FullFeaturePhase,
			TaskTag:                 req.TaskTag,
			StartTime:               req.StartTime,
			ISCSITaskManagementFunc: ISCSITaskManagementFunc{Result: tmfResult},
		}
		return false, s.writeFullFeatureResponse(conn, resp)

	case OpLogoutReq:
		inflight.Wait()
		s.advanceSessionCmdSN(sess, req)
		s.setClientStatus(false)
		resp := &ISCSICommand{
			OpCode:    OpLogoutResp,
			Final:     true,
			TaskTag:   req.TaskTag,
			StartTime: req.StartTime,
		}
		_ = s.writeFullFeatureResponse(conn, resp)
		return true, nil

	case OpSNACKReq:
		snackType := req.SCSIOpCode & 0x03
		switch snackType {
		case SNACK_TYPE_DATA_ACK, SNACK_TYPE_STATUS_ACK:
			resp := &ISCSICommand{
				OpCode:  OpNoopIn,
				Final:   true,
				TaskTag: req.TaskTag,
			}
			return false, s.writeFullFeatureResponse(conn, resp)
		case SNACK_TYPE_DATA_R2T:
			sess.PendingTasksMutex.RLock()
			task := sess.PendingTasks.GetByTag(req.ReferencedTaskTag)
			sess.PendingTasksMutex.RUnlock()
			if task == nil {
				return false, s.writeFullFeatureResponse(conn, &ISCSICommand{
					OpCode:  OpReject,
					Final:   true,
					NSG:     FullFeaturePhase,
					TaskTag: req.TaskTag,
				})
			}
			task.r2tSN = req.R2TSN
			return false, s.sendFullFeatureR2T(conn, task)
		default:
			return false, s.writeFullFeatureResponse(conn, &ISCSICommand{
				OpCode:  OpReject,
				Final:   true,
				NSG:     FullFeaturePhase,
				TaskTag: req.TaskTag,
			})
		}

	default:
		return false, s.writeFullFeatureResponse(conn, &ISCSICommand{
			OpCode:  OpReject,
			Final:   true,
			NSG:     FullFeaturePhase,
			TaskTag: req.TaskTag,
		})
	}
}

func (s *ISCSITargetDriver) sendFullFeatureR2T(conn *iscsiConnection, task *iscsiTask) error {
	desired := uint32(task.r2tCount)
	if val := conn.loginParam.sessionParam[ISCSI_PARAM_MAX_BURST].Value; val > 0 && task.r2tCount > int(val) {
		desired = uint32(val)
	}
	resp := &ISCSICommand{
		OpCode:        OpReady,
		Final:         true,
		TaskTag:       task.tag,
		R2TSN:         task.r2tSN,
		BufferOffset:  uint32(task.offset),
		DesiredLength: desired,
	}
	return s.writeFullFeatureResponse(conn, resp)
}

func (s *ISCSITargetDriver) dispatchSCSITask(
	conn *iscsiConnection,
	task *iscsiTask,
	sem chan struct{},
	inflight *sync.WaitGroup,
) {
	sem <- struct{}{}
	inflight.Add(1)
	go func() {
		defer func() {
			<-sem
			inflight.Done()
		}()
		task.state = taskSCSI
		if err := s.SCSI.AddCommandQueue(conn.session.Target.SCSITarget.TID, task.scmd); err != nil {
			log.Errorf("SCSI command execution failed: %v", err)
			task.scmd.Result = api.SAMStatCheckCondition.Stat
			scsi.BuildSenseData(task.scmd, scsi.HARDWARE_ERROR, scsi.ASC_INTERNAL_TGT_FAILURE)
		}
		oc := OpCode(OpSCSIResp)
		if task.scmd.Direction == api.SCSIDataRead && task.scmd.Result == 0 && task.scmd.SenseBuffer == nil && task.cmd.ExpectedDataLen != 0 {
			oc = OpSCSIIn
		}
		resp := buildSCSIResponsePDU(task.cmd, task.scmd, oc)
		if err := s.writeFullFeatureResponse(conn, resp); err != nil {
			log.Errorf("failed writing SCSI response for tag 0x%x: %v", task.tag, err)
			_ = conn.conn.Close()
		}
	}()
}

func buildSCSIResponsePDU(req *ISCSICommand, scmd *api.SCSICommand, oc OpCode) *ISCSICommand {
	resp := &ISCSICommand{
		OpCode:          oc,
		SCSIOpCode:      req.SCSIOpCode,
		Immediate:       true,
		Final:           true,
		SCSIResponse:    0x00,
		HasStatus:       true,
		Status:          scmd.Result,
		TaskTag:         req.TaskTag,
		ExpectedDataLen: req.ExpectedDataLen,
		StartTime:       req.StartTime,
	}
	if scmd.Result != 0 && scmd.SenseBuffer != nil {
		length := util.MarshalUint32(scmd.SenseBuffer.Length)
		resp.RawData = append(length[2:4], scmd.SenseBuffer.Buffer...)
	} else if scmd.Direction == api.SCSIDataRead || scmd.Direction == api.SCSIDataWrite {
		if scmd.InSDBBuffer != nil {
			resp.Resid = scmd.InSDBBuffer.Resid
			if resp.Resid != 0 && resp.Resid < scmd.InSDBBuffer.Length {
				resp.RawData = scmd.InSDBBuffer.Buffer[:resp.Resid]
			} else {
				resp.RawData = scmd.InSDBBuffer.Buffer
			}
		} else {
			resp.RawData = []byte{}
		}
	}
	return resp
}

func (s *ISCSITargetDriver) writeFullFeatureResponse(conn *iscsiConnection, resp *ISCSICommand) error {
	conn.txMu.Lock()
	defer conn.txMu.Unlock()

	expCmdSN, maxCmdSN := s.sessionCmdWindow(conn.session)
	resp.ExpCmdSN = expCmdSN
	resp.MaxCmdSN = maxCmdSN

	if s.enableStats && (resp.OpCode == OpSCSIResp || resp.OpCode == OpSCSIIn) {
		s.updateStatsForResp(resp)
	}

	if resp.OpCode == OpSCSIIn {
		segmentLen := conn.maxRecvDataSegmentLength
		if segmentLen == 0 {
			segmentLen = MaxRecvDataSegmentLength
		}
		maxCount := conn.maxSeqCount
		if maxCount == 0 {
			maxCount = 1
		}
		transferLen := len(resp.RawData)
		var (
			offset uint32
			count  uint32
			dataSN uint32
		)
		for {
			pdu := *resp
			pdu.BufferOffset = offset
			pdu.DataSN = dataSN
			if int(offset+segmentLen) < transferLen {
				count++
				pdu.Final = false
				pdu.FinalInSeq = count >= maxCount
				if pdu.FinalInSeq {
					count = 0
				}
				pdu.DataLen = int(segmentLen)
				pdu.StatSN = 0
				offset += segmentLen
			} else {
				pdu.Final = true
				pdu.FinalInSeq = true
				pdu.DataLen = transferLen - int(offset)
				if pdu.HasStatus {
					pdu.StatSN = conn.statSN
					conn.statSN++
				} else {
					pdu.StatSN = 0
				}
			}
			if _, err := conn.write(pdu.dataInBytes()); err != nil {
				return err
			}
			if pdu.Final {
				break
			}
			dataSN++
		}
		return conn.flush()
	}

	resp.StatSN = conn.statSN
	if resp.OpCode != OpReady && !(resp.OpCode == OpNoopIn && resp.TaskTag == 0xffffffff) {
		conn.statSN++
	}
	if _, err := conn.write(resp.Bytes()); err != nil {
		return err
	}
	return conn.flush()
}
