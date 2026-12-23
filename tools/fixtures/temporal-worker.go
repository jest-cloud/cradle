// A disposable test worker. Each namespace uses the same queue and schedule IDs.
package main

import (
	"context"
	"fmt"
	"os"
	"time"

	"go.temporal.io/sdk/client"
	"go.temporal.io/sdk/worker"
	"go.temporal.io/sdk/workflow"
)

func verify(err error) {
	if err != nil {
		panic(err)
	}
}

func Scheduled(ctx workflow.Context, marker string) (string, error) {
	return workflow.GetInfo(ctx).Namespace + "/" + marker, nil
}

func main() {
	ctx, cancel := context.WithTimeout(context.Background(), 40*time.Second)
	defer cancel()
	namespace := os.Getenv("TENANT")
	if namespace == "" {
		panic("namespace required")
	}
	c, err := client.DialContext(ctx, client.Options{HostPort: "jobs:7233", Namespace: namespace})
	verify(err)
	defer c.Close()
	const queue = "shared-queue-name"
	const id = "daily"
	marker := os.Args[2]
	schedules := c.ScheduleClient()
	handle := schedules.GetHandle(ctx, id)
	if os.Args[1] == "init" {
		w := worker.New(c, queue, worker.Options{})
		w.RegisterWorkflow(Scheduled)
		verify(w.Start())
		defer w.Stop()
		_, err := schedules.Create(ctx, client.ScheduleOptions{
			ID:     id,
			Spec:   client.ScheduleSpec{Intervals: []client.ScheduleIntervalSpec{{Every: 24 * time.Hour}}},
			Paused: true,
			Action: &client.ScheduleWorkflowAction{ID: "visit", TaskQueue: queue, Workflow: Scheduled, Args: []interface{}{marker}},
		})
		verify(err)
		verify(handle.Trigger(ctx, client.ScheduleTriggerOptions{}))
	}
	for {
		desc, err := handle.Describe(ctx)
		verify(err)
		if len(desc.Info.RecentActions) > 0 {
			run := desc.Info.RecentActions[0].StartWorkflowResult
			var result string
			verify(c.GetWorkflow(ctx, run.WorkflowID, run.FirstExecutionRunID).Get(ctx, &result))
			if result != namespace+"/"+marker {
				panic("crossed namespace boundary")
			}
			fmt.Println("schedule verified")
			return
		}
		time.Sleep(250 * time.Millisecond)
	}
}
