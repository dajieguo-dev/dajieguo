package dajieguo

import (
	"context"
	"errors"
	"fmt"
	"os"
	"strconv"
	"sync/atomic"
	"time"
)

// ReplayWindow 与 event/subscribe 应答中的 replay 字段一致。
type ReplayWindow struct {
	Count        int    `json:"count"`
	Truncated    bool   `json:"truncated"`
	FirstSeq     string `json:"first_seq,omitempty"`
	NextAfterSeq string `json:"next_after_seq,omitempty"`
}

// EventPageFilter 是按序号补读过滤条件；AfterSeq 为十进制字符串游标（兼容 Cursor 别名）。
type EventPageFilter struct {
	SessionID string
	RunID     string
	AfterSeq  string
	Cursor    string
	UntilSeq  string
	Limit     int
	// MaxPages 仅用于 ReadEvents 自动翻页；<=0 表示读完所有页。
	MaxPages int
	Timeout  time.Duration
}

// EventPage 是按序号升序排列的一页持久事件。
type EventPage struct {
	Events       []RunEvent
	Count        int
	NextAfterSeq string
	WatermarkSeq string
	FirstSeq     string
	Truncated    bool
}

type replayCollector struct {
	events []RunEvent
}

type replayPageWire struct {
	SubscriptionID string        `json:"subscription_id"`
	WatermarkSeq   string        `json:"watermark_seq"`
	Replay         *ReplayWindow `json:"replay"`
}

// ReadEventsPage 通过带固定上界（replay_until_seq）的 event/subscribe 读取一页已提交事件，
// 不创建也不替换实时订阅；返回的 NextAfterSeq 可直接作为下一次 AfterSeq。
func (c *Client) ReadEventsPage(ctx context.Context, filter EventPageFilter) (EventPage, error) {
	if filter.SessionID == "" || filter.SessionID == "*" {
		return EventPage{}, &ProtocolError{Message: "read events requires a specific session_id"}
	}
	rawAfter := filter.AfterSeq
	if rawAfter == "" {
		rawAfter = filter.Cursor
	}
	if rawAfter == "" {
		rawAfter = "0"
	}
	after, ok := parseWireSeq(rawAfter)
	if !ok {
		return EventPage{}, &ProtocolError{Message: "invalid after_seq"}
	}
	until := u64MaxSeqString
	if filter.UntilSeq != "" {
		u, ok := parseWireSeq(filter.UntilSeq)
		if !ok {
			return EventPage{}, &ProtocolError{Message: "invalid until_seq"}
		}
		until = strconv.FormatUint(u, 10)
	}
	limit := filter.Limit
	if limit <= 0 {
		limit = 200
	}
	if limit > 1000 {
		limit = 1000
	}
	budget := filter.Timeout
	if budget <= 0 {
		budget = c.timeout
	}
	started := time.Now()
	ctx, cancel := context.WithTimeout(ctx, budget)
	defer cancel()

	subID := fmt.Sprintf("replay-%d-%d", os.Getpid(), atomic.AddUint64(&c.nextSubID, 1))
	col := &replayCollector{}
	c.mu.Lock()
	c.replaySubs[subID] = col
	c.mu.Unlock()
	defer func() {
		c.mu.Lock()
		delete(c.replaySubs, subID)
		c.mu.Unlock()
	}()

	params := map[string]any{
		"session_id":       filter.SessionID,
		"subscription_id":  subID,
		"after_seq":        strconv.FormatUint(after, 10),
		"replay_until_seq": until,
		"replay_limit":     limit,
	}
	if filter.RunID != "" {
		params["run_id"] = filter.RunID
	}
	var result replayPageWire
	if err := c.request(ctx, "event/subscribe", params, &result, budget); err != nil {
		return EventPage{}, err
	}
	window := ReplayWindow{}
	if result.Replay != nil {
		window = *result.Replay
	}
	expected := window.Count
	for {
		c.mu.Lock()
		n := len(col.events)
		c.mu.Unlock()
		if n >= expected {
			break
		}
		if err := ctx.Err(); err != nil {
			if errors.Is(err, context.DeadlineExceeded) {
				return EventPage{}, c.timeoutError("request", "event/subscribe", time.Since(started), budget)
			}
			return EventPage{}, err
		}
		if err := c.hasError(); err != nil {
			return EventPage{}, err
		}
		timer := time.NewTimer(5 * time.Millisecond)
		select {
		case <-timer.C:
		case <-ctx.Done():
			timer.Stop()
		}
	}

	c.mu.Lock()
	raw := append([]RunEvent(nil), col.events[:expected]...)
	c.mu.Unlock()
	events := make([]RunEvent, 0, len(raw))
	seen := make(map[runKey]struct{}, len(raw))
	for _, ev := range raw {
		sid := ev.SessionID
		if sid == "" {
			sid = filter.SessionID
		}
		if seq, ok := parseWireSeq(ev.Seq); ok {
			key := runKey{session: sid, run: strconv.FormatUint(seq, 10)}
			if _, dup := seen[key]; dup {
				continue
			}
			seen[key] = struct{}{}
		}
		events = append(events, ev)
	}
	return EventPage{
		Events:       events,
		Count:        len(events),
		NextAfterSeq: window.NextAfterSeq,
		WatermarkSeq: result.WatermarkSeq,
		FirstSeq:     window.FirstSeq,
		Truncated:    window.Truncated,
	}, nil
}

// ReadEvents 自动翻页按序号升序补读持久事件，并按 (session_id, seq) 去重。
func (c *Client) ReadEvents(ctx context.Context, filter EventPageFilter) ([]RunEvent, error) {
	rawAfter := filter.AfterSeq
	if rawAfter == "" {
		rawAfter = filter.Cursor
	}
	if rawAfter == "" {
		rawAfter = "0"
	}
	after, ok := parseWireSeq(rawAfter)
	if !ok {
		return nil, &ProtocolError{Message: "invalid after_seq"}
	}
	cursor := strconv.FormatUint(after, 10)
	out := make([]RunEvent, 0)
	seen := make(map[runKey]struct{})
	pages := 0
	for {
		pageFilter := filter
		pageFilter.AfterSeq = cursor
		pageFilter.Cursor = ""
		page, err := c.ReadEventsPage(ctx, pageFilter)
		if err != nil {
			return nil, err
		}
		for _, ev := range page.Events {
			sid := ev.SessionID
			if sid == "" {
				sid = filter.SessionID
			}
			if seq, ok := parseWireSeq(ev.Seq); ok {
				key := runKey{session: sid, run: strconv.FormatUint(seq, 10)}
				if _, dup := seen[key]; dup {
					continue
				}
				seen[key] = struct{}{}
			}
			out = append(out, ev)
		}
		pages++
		if page.NextAfterSeq == "" || page.NextAfterSeq == cursor || (filter.MaxPages > 0 && pages >= filter.MaxPages) {
			break
		}
		next, ok := parseWireSeq(page.NextAfterSeq)
		if !ok {
			return nil, &ProtocolError{Message: "invalid next_after_seq cursor"}
		}
		cursor = strconv.FormatUint(next, 10)
	}
	return out, nil
}

// GetTerminal 直接查询服务端 run/status（无该能力时退回 run/result）核对终态。
// 运行仍在进行时返回 (nil, nil)，不依赖实时事件流。
func (c *Client) GetTerminal(ctx context.Context, sessionID, runID string) (*RunFinished, error) {
	method := "run/status"
	if !c.hasCapability("run/status") {
		method = "run/result"
	}
	params := map[string]any{"run_id": runID}
	if sessionID != "" {
		params["session_id"] = sessionID
	}
	var result RunFinished
	if err := c.request(ctx, method, params, &result, 0); err != nil {
		return nil, err
	}
	if result.Status == "running" {
		return nil, nil
	}
	c.cacheResult(result)
	return &result, nil
}

// ApprovalResolveParams 是 approval/resolve 的参数。
type ApprovalResolveParams struct {
	InteractionID  string
	CallID         string
	RootSessionID  string
	PolicyRevision string
	// AllowOnce 为 true 表示批准一次；false 表示拒绝并可附 Feedback。
	AllowOnce bool
	Feedback  string
}

// ResolveApproval 回复一条审批请求，返回服务端 ControlResult 字符串（accepted/stale/already_done 等）。
func (c *Client) ResolveApproval(ctx context.Context, p ApprovalResolveParams) (string, error) {
	var decision any = map[string]any{"deny": map[string]any{"feedback": nil}}
	if p.AllowOnce {
		decision = "allow_once"
	} else if p.Feedback != "" {
		decision = map[string]any{"deny": map[string]any{"feedback": p.Feedback}}
	}
	rev := p.PolicyRevision
	if rev == "" {
		rev = "0"
	}
	wire := map[string]any{
		"interaction_id":  p.InteractionID,
		"call_id":         p.CallID,
		"root_session_id": p.RootSessionID,
		"policy_revision": rev,
		"decision":        decision,
	}
	var result struct {
		Result string `json:"result"`
	}
	if err := c.request(ctx, "approval/resolve", wire, &result, 0); err != nil {
		return "", err
	}
	return result.Result, nil
}
