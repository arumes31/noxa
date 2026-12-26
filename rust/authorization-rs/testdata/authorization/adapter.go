// Package authorization is the bridge side of internal/authorization: one
// function for each export, with plain values. A method of RoleEvaluator
// takes the policy the evaluator is made of. A list that comes in nil goes
// to Go nil, and an empty one empty; a list that comes out is never nil,
// because the Rust port has one empty list. A context is a number: 0 goes
// on, 1 is cancelled, 2 is past its deadline.
package authorization

import (
	"context"
	"errors"
	"time"

	auth "noxa/internal/authorization"
)

// CapabilityInfo is authorization.CapabilityInfo with plain fields.
type CapabilityInfo struct {
	Key      string
	Group    string
	English  string
	German   string
	Channel  bool
	Requires []string
}

// Capabilities is authorization.Capabilities.
func Capabilities() []CapabilityInfo {
	result := []CapabilityInfo{}
	for _, info := range auth.Capabilities() {
		requires := []string{}
		for _, required := range info.Requires {
			requires = append(requires, string(required))
		}
		result = append(result, CapabilityInfo{string(info.Key), info.Group, info.English, info.German, info.Channel, requires})
	}
	return result
}

// Role is authorization.Role. HasIconImage tells a nil IconImage from an empty one.
type Role struct {
	ID                int64
	Name              string
	Position          int
	Color             string
	Icon              string
	HasIconImage      bool
	IconImage         string
	Hoist             bool
	Mentionable       bool
	DeletionProtected bool
	Permissions       []string
}

// Member is authorization.RoleMember.
type Member struct {
	UserID  int64
	RoleIDs []int64
}

// Override is authorization.RoleOverride.
type Override struct {
	RoleID     int64
	UserID     int64
	Capability string
	Effect     string
}

// Channel is authorization.ChannelPolicy.
type Channel struct {
	SystemKind string
	ChannelID  int64
	ParentID   int64
	Synced     bool
	Overrides  []Override
}

// Policy is authorization.RolePolicy.
type Policy struct {
	Revision            int64
	OwnerID             int64
	EveryoneID          int64
	DefaultMemberRoleID int64
	Roles               []Role
	Members             []Member
	Channels            []Channel
}

func role(r Role) auth.Role {
	result := auth.Role{ID: r.ID, Name: r.Name, Position: r.Position, Color: r.Color, Icon: r.Icon, Hoist: r.Hoist, Mentionable: r.Mentionable, DeletionProtected: r.DeletionProtected}
	if r.HasIconImage {
		result.IconImage = &r.IconImage
	}
	if r.Permissions != nil {
		result.Permissions = []auth.Capability{}
	}
	for _, permission := range r.Permissions {
		result.Permissions = append(result.Permissions, auth.Capability(permission))
	}
	return result
}

func channel(c Channel) auth.ChannelPolicy {
	result := auth.ChannelPolicy{SystemKind: c.SystemKind, ChannelID: c.ChannelID, ParentID: c.ParentID, Synced: c.Synced}
	if c.Overrides != nil {
		result.Overrides = []auth.RoleOverride{}
	}
	for _, o := range c.Overrides {
		result.Overrides = append(result.Overrides, auth.RoleOverride{RoleID: o.RoleID, UserID: o.UserID, Capability: auth.Capability(o.Capability), Effect: auth.OverrideEffect(o.Effect)})
	}
	return result
}

func policy(p Policy) auth.RolePolicy {
	result := auth.RolePolicy{Revision: p.Revision, OwnerID: p.OwnerID, EveryoneID: p.EveryoneID, DefaultMemberRoleID: p.DefaultMemberRoleID}
	if p.Roles != nil {
		result.Roles = []auth.Role{}
	}
	for _, r := range p.Roles {
		result.Roles = append(result.Roles, role(r))
	}
	if p.Members != nil {
		result.Members = []auth.RoleMember{}
	}
	for _, m := range p.Members {
		result.Members = append(result.Members, auth.RoleMember{UserID: m.UserID, RoleIDs: m.RoleIDs})
	}
	if p.Channels != nil {
		result.Channels = []auth.ChannelPolicy{}
	}
	for _, c := range p.Channels {
		result.Channels = append(result.Channels, channel(c))
	}
	return result
}

func roleOut(r auth.Role) Role {
	result := Role{ID: r.ID, Name: r.Name, Position: r.Position, Color: r.Color, Icon: r.Icon, HasIconImage: r.IconImage != nil, IconImage: auth.RoleIconImage(r.IconImage), Hoist: r.Hoist, Mentionable: r.Mentionable, DeletionProtected: r.DeletionProtected, Permissions: []string{}}
	for _, permission := range r.Permissions {
		result.Permissions = append(result.Permissions, string(permission))
	}
	return result
}

func overridesOut(overrides []auth.RoleOverride) []Override {
	result := []Override{}
	for _, o := range overrides {
		result = append(result, Override{o.RoleID, o.UserID, string(o.Capability), string(o.Effect)})
	}
	return result
}

func policyOut(p auth.RolePolicy) Policy {
	result := Policy{Revision: p.Revision, OwnerID: p.OwnerID, EveryoneID: p.EveryoneID, DefaultMemberRoleID: p.DefaultMemberRoleID, Roles: []Role{}, Members: []Member{}, Channels: []Channel{}}
	for _, r := range p.Roles {
		result.Roles = append(result.Roles, roleOut(r))
	}
	for _, m := range p.Members {
		result.Members = append(result.Members, Member{m.UserID, append([]int64{}, m.RoleIDs...)})
	}
	for _, c := range p.Channels {
		result.Channels = append(result.Channels, Channel{c.SystemKind, c.ChannelID, c.ParentID, c.Synced, overridesOut(c.Overrides)})
	}
	return result
}

func contextOf(state int) context.Context {
	ctx := context.Background()
	switch state {
	case 1:
		cancelled, cancel := context.WithCancel(ctx)
		cancel()
		return cancelled
	case 2:
		expired, cancel := context.WithDeadline(ctx, time.Unix(0, 0))
		cancel()
		return expired
	}
	return ctx
}

// StarterRoles is authorization.StarterRoles.
func StarterRoles() []Role {
	result := []Role{}
	for _, r := range auth.StarterRoles() {
		result = append(result, roleOut(r))
	}
	return result
}

// MaxRoleIconBytes is the constant of that name.
func MaxRoleIconBytes() int { return auth.MaxRoleIconBytes }

// MaxRoleIconDimension is the constant of that name.
func MaxRoleIconDimension() int { return auth.MaxRoleIconDimension }

// MaxRoleIconImagesEncoded is the constant of that name.
func MaxRoleIconImagesEncoded() int { return auth.MaxRoleIconImagesEncoded }

// RoleIconImage is authorization.RoleIconImage; without has the pointer is nil.
func RoleIconImage(has bool, value string) string {
	if !has {
		return auth.RoleIconImage(nil)
	}
	return auth.RoleIconImage(&value)
}

// The exported error values, each answered as the error it is.

func ErrAuthorizationUnavailable() error   { return auth.ErrAuthorizationUnavailable }
func ErrAuthorizationBusy() error          { return auth.ErrAuthorizationBusy }
func ErrLifecycleUnchanged() error         { return auth.ErrLifecycleUnchanged }
func ErrEnforcementPending() error         { return auth.ErrEnforcementPending }
func ErrRoleForbidden() error              { return auth.ErrRoleForbidden }
func ErrRoleConflict() error               { return auth.ErrRoleConflict }
func ErrRoleInvalid() error                { return auth.ErrRoleInvalid }
func ErrRolesNotConfigured() error         { return auth.ErrRolesNotConfigured }
func ErrRolesInactive() error              { return auth.ErrRolesInactive }
func ErrIncompatibleAdministration() error { return auth.ErrIncompatibleAdministration }

// Query names a user (Actor), a second user (Target), a channel, a role and
// a capability; a method reads the ones it takes.
type Query struct {
	Actor      int64
	Target     int64
	Channel    int64
	Role       int64
	Capability string
}

// Decision is authorization.RoleDecision.
type Decision struct {
	Allowed     bool
	Reason      string
	RoleIDs     []int64
	ChannelID   int64
	Requirement string
	Revision    int64
}

// Appearance is authorization.RoleAppearance.
type Appearance struct {
	ID       int64
	Name     string
	Position int
	Color    string
	Icon     string
	Hoist    bool
}

// Answer is what the methods of one evaluator say to one query.
type Answer struct {
	Decision             Decision
	HighestRole          int
	EffectiveOverrides   []Override
	CanManageMember      bool
	CanMoveMember        bool
	CanManageRole        bool
	CanManageChannelRole bool
	MemberAppearance     []Appearance
	RoleImage            string
}

// Evaluator is NewRoleEvaluator and, for every query, Evaluate, HighestRole,
// EffectiveOverrides, CanManageMember, CanMoveMember, CanManageRole,
// CanManageChannelRole, MemberAppearance and RoleImage.
func Evaluator(p Policy, queries []Query) ([]Answer, error) {
	e, err := auth.NewRoleEvaluator(policy(p))
	if err != nil {
		return nil, err
	}
	result := []Answer{}
	for _, q := range queries {
		d := e.Evaluate(q.Actor, q.Channel, auth.Capability(q.Capability))
		appearance := []Appearance{}
		for _, a := range e.MemberAppearance(q.Actor) {
			appearance = append(appearance, Appearance{a.ID, a.Name, a.Position, a.Color, a.Icon, a.Hoist})
		}
		result = append(result, Answer{
			Decision:             Decision{d.Allowed, d.Reason, append([]int64{}, d.RoleIDs...), d.ChannelID, string(d.Requirement), d.Revision},
			HighestRole:          e.HighestRole(q.Actor),
			EffectiveOverrides:   overridesOut(e.EffectiveOverrides(q.Channel)),
			CanManageMember:      e.CanManageMember(q.Actor, q.Target),
			CanMoveMember:        e.CanMoveMember(q.Actor, q.Target),
			CanManageRole:        e.CanManageRole(q.Actor, q.Role),
			CanManageChannelRole: e.CanManageChannelRole(q.Actor, q.Channel, q.Role),
			MemberAppearance:     appearance,
			RoleImage:            e.RoleImage(q.Role),
		})
	}
	return result, nil
}

// Evaluate is NewRoleEvaluator and RoleEvaluator.Evaluate for every user in
// every channel with every capability, in that order.
func Evaluate(p Policy, userIDs, channelIDs []int64, capabilities []string) ([]Decision, error) {
	e, err := auth.NewRoleEvaluator(policy(p))
	if err != nil {
		return nil, err
	}
	result := []Decision{}
	for _, userID := range userIDs {
		for _, channelID := range channelIDs {
			for _, capability := range capabilities {
				d := e.Evaluate(userID, channelID, auth.Capability(capability))
				result = append(result, Decision{d.Allowed, d.Reason, append([]int64{}, d.RoleIDs...), d.ChannelID, string(d.Requirement), d.Revision})
			}
		}
	}
	return result, nil
}

// EvaluatorPolicy is NewRoleEvaluator and RoleEvaluator.Policy.
func EvaluatorPolicy(p Policy) (Policy, error) {
	e, err := auth.NewRoleEvaluator(policy(p))
	if err != nil {
		return Policy{}, err
	}
	return policyOut(e.Policy()), nil
}

// BoundedPolicy is RoleEvaluator.BoundedPolicy.
func BoundedPolicy(p Policy, ctx int, limit int) (Policy, error) {
	e, err := auth.NewRoleEvaluator(policy(p))
	if err != nil {
		return Policy{}, err
	}
	bounded, err := e.BoundedPolicy(contextOf(ctx), limit)
	return policyOut(bounded), err
}

// ImpactDescendants is RoleEvaluator.ImpactDescendants.
func ImpactDescendants(p Policy, ctx int, actorID, sourceID int64) ([]int64, error) {
	e, err := auth.NewRoleEvaluator(policy(p))
	if err != nil {
		return nil, err
	}
	ids, err := e.ImpactDescendants(contextOf(ctx), actorID, sourceID)
	return append([]int64{}, ids...), err
}

// RevokedReadScopes is authorization.RevokedReadScopes of two policies.
func RevokedReadScopes(before, after Policy) ([]int64, error) {
	old, err := auth.NewRoleEvaluator(policy(before))
	if err != nil {
		return nil, err
	}
	next, err := auth.NewRoleEvaluator(policy(after))
	if err != nil {
		return nil, err
	}
	return append([]int64{}, auth.RevokedReadScopes(old, next)...), nil
}

// RoleChange is authorization.RoleChange.
type RoleChange struct {
	Kind                   string
	ExpectedRevision       int64
	Role                   Role
	RoleID                 int64
	RoleIDs                []int64
	UserID                 int64
	MemberUniqueID         string
	Channel                Channel
	KeepDeletionProtection bool
}

func roleChange(c RoleChange) auth.RoleChange {
	return auth.RoleChange{Kind: auth.RoleChangeKind(c.Kind), ExpectedRevision: c.ExpectedRevision, Role: role(c.Role), RoleID: c.RoleID, RoleIDs: c.RoleIDs, UserID: c.UserID, MemberUniqueID: c.MemberUniqueID, Channel: channel(c.Channel), KeepDeletionProtection: c.KeepDeletionProtection}
}

// ApplyRoleChange is authorization.ApplyRoleChange.
func ApplyRoleChange(p Policy, actorID int64, change RoleChange) (Policy, error) {
	next, err := auth.ApplyRoleChange(policy(p), actorID, roleChange(change))
	return policyOut(next), err
}

// TreeChange is authorization.ChannelTreeChange. HasOrderIndex tells a nil
// OrderIndex from zero.
type TreeChange struct {
	Kind             string
	ExpectedRevision int64
	ChannelID        int64
	ParentID         int64
	Temporary        bool
	Access           Channel
	SyncToParent     bool
	HasOrderIndex    bool
	OrderIndex       int32
}

func treeChange(c TreeChange) auth.ChannelTreeChange {
	result := auth.ChannelTreeChange{Kind: auth.ChannelChangeKind(c.Kind), ExpectedRevision: c.ExpectedRevision, ChannelID: c.ChannelID, ParentID: c.ParentID, Temporary: c.Temporary, Access: channel(c.Access), SyncToParent: c.SyncToParent}
	if c.HasOrderIndex {
		result.OrderIndex = &c.OrderIndex
	}
	return result
}

// ApplyChannelTreeChange is authorization.ApplyChannelTreeChange.
func ApplyChannelTreeChange(p Policy, actorID int64, change TreeChange) (Policy, error) {
	next, err := auth.ApplyChannelTreeChange(policy(p), actorID, treeChange(change))
	return policyOut(next), err
}

// Change is authorization.AccessImpactChange.
type Change struct {
	Capability string
	Before     bool
	After      bool
}

// MemberImpact is authorization.MemberAccessImpact.
type MemberImpact struct {
	UserID      int64
	Changes     []Change
	Permissions []Change
}

// RoleImpact is authorization.RoleAccessImpact.
type RoleImpact struct {
	RoleID  int64
	Name    string
	Changes []Change
}

// Impact is authorization.ChannelAccessImpact.
type Impact struct {
	Revision  int64
	ChannelID int64
	Members   []MemberImpact
	Roles     []RoleImpact
}

func changesOut(changes []auth.AccessImpactChange) []Change {
	result := []Change{}
	for _, c := range changes {
		result = append(result, Change{string(c.Capability), c.Before, c.After})
	}
	return result
}

func impactOut(impact auth.ChannelAccessImpact) Impact {
	result := Impact{Revision: impact.Revision, ChannelID: impact.ChannelID, Members: []MemberImpact{}, Roles: []RoleImpact{}}
	for _, m := range impact.Members {
		result.Members = append(result.Members, MemberImpact{m.UserID, changesOut(m.Changes), changesOut(m.Permissions)})
	}
	for _, r := range impact.Roles {
		result.Roles = append(result.Roles, RoleImpact{r.RoleID, r.Name, changesOut(r.Changes)})
	}
	return result
}

// PreviewChannelAccessInScope is the function of that name.
func PreviewChannelAccessInScope(ctx int, p Policy, actorID int64, change RoleChange, scopeID int64, userIDs []int64) (Impact, error) {
	impact, err := auth.PreviewChannelAccessInScope(contextOf(ctx), policy(p), actorID, roleChange(change), scopeID, userIDs)
	return impactOut(impact), err
}

// PreviewChannelTreeInScope is the function of that name.
func PreviewChannelTreeInScope(ctx int, p Policy, actorID int64, change TreeChange, previewScopeID int64, userIDs []int64) (Impact, error) {
	impact, err := auth.PreviewChannelTreeInScope(contextOf(ctx), policy(p), actorID, treeChange(change), previewScopeID, userIDs)
	return impactOut(impact), err
}

// Failure is an error a callback or the storage answers: kind 0 none, 1 an
// error with Text, 2 ErrLifecycleUnchanged, 3 ErrRoleForbidden, 4
// ErrRoleInvalid, 5 ErrRoleConflict, 6 ErrAuthorizationUnavailable. As what
// the storage fails with, 7 lets it read, and it answers a change with the
// policy it would save and an error with Text, and saves nothing.
type Failure struct {
	Kind int
	Text string
}

func (f Failure) err() error {
	switch f.Kind {
	case 0:
		return nil
	case 2:
		return auth.ErrLifecycleUnchanged
	case 3:
		return auth.ErrRoleForbidden
	case 4:
		return auth.ErrRoleInvalid
	case 5:
		return auth.ErrRoleConflict
	case 6:
		return auth.ErrAuthorizationUnavailable
	}
	return errors.New(f.Text)
}

// Step is one call of a method of Authority. Op is 0 to put Storage (what
// the storage fails with) and, with HasPolicy, Policy in the storage, 1 WithAccess,
// 2 WithPolicy, 3 TryWithPolicy, 4 WithExclusivePolicy (with Nested its
// effect calls TryWithPolicy), 5 RolePolicy, 6 ChangeRolePolicy, 7
// ChangeRolePolicyValidated (without HasValidate its check is nil), 8 ChangeLifecyclePolicy, 9
// ChangeLifecyclePolicyValidated, 10 Reload, 11 RefreshIfChanged. The
// storage applies a role change with ApplyRoleChange unless Storage fails;
// with CancelInCommit it first cancels the context of the caller. The commit
// of a lifecycle change saves Policy, with HasPolicy, and answers Commit.
type Step struct {
	Op               int
	Ctx              int
	ActorID          int64
	ChannelID        int64
	Capability       string
	Effect           Failure
	Nested           bool
	Change           RoleChange
	CancelInCommit   bool
	HasValidate      bool
	Validate         Failure
	ExpectedRevision int64
	Commit           Failure
	HasPolicy        bool
	Policy           Policy
	Storage          Failure
	Reconcile        Failure
	AdmittedUserID   int64
	HasNoLiveSession bool
	NoLiveSession    bool
}

// Outcome is what a step answered and which callbacks ran in it: Seen has
// the revision each effect was given, Reconciled the revisions before and
// after of each reconciliation, Asked the users noLiveSession was asked for,
// Stored the revision in the storage after the step.
type Outcome struct {
	Error       string
	Unavailable bool
	Policy      Policy
	Seen        []int64
	Reconciled  []int64
	Asked       []int64
	Nested      string
	Stored      int64
}

type storage struct {
	policy  auth.RolePolicy
	failure Failure
	cancel  func()
}

func (s *storage) RolePolicy(context.Context) (auth.RolePolicy, error) {
	if err := s.failure.err(); err != nil && s.failure.Kind != 7 {
		return auth.RolePolicy{}, err
	}
	return s.policy, nil
}

func (s *storage) ChangeRolePolicy(ctx context.Context, actorID int64, change auth.RoleChange) (auth.RolePolicy, error) {
	s.cancel()
	if err := ctx.Err(); err != nil {
		return auth.RolePolicy{}, err
	}
	if err := s.failure.err(); err != nil && s.failure.Kind != 7 {
		return auth.RolePolicy{}, err
	}
	next, err := auth.ApplyRoleChange(s.policy, actorID, change)
	if err != nil {
		return auth.RolePolicy{}, err
	}
	if s.failure.Kind == 7 {
		return next, s.failure.err()
	}
	s.policy = next
	return next, nil
}

// Authority is one life of an Authority: NewAuthority on the first policy,
// whose error is the error of the call, and then the steps.
func Authority(first Policy, steps []Step) ([]Outcome, error) {
	store := &storage{policy: policy(first), cancel: func() {}}
	var step Step
	var out *Outcome
	reconcile := func(ctx context.Context, before, after *auth.RoleEvaluator) error {
		out.Reconciled = append(out.Reconciled, before.Policy().Revision, after.Policy().Revision)
		if err := ctx.Err(); err != nil {
			return err
		}
		return step.Reconcile.err()
	}
	a, err := auth.NewAuthority(context.Background(), store, reconcile)
	if err != nil {
		return nil, err
	}
	effect := func(e *auth.RoleEvaluator) error {
		out.Seen = append(out.Seen, e.Policy().Revision)
		return step.Effect.err()
	}
	result := []Outcome{}
	for _, step = range steps {
		out = &Outcome{Seen: []int64{}, Reconciled: []int64{}, Asked: []int64{}}
		ctx, cancel := context.WithCancel(contextOf(step.Ctx))
		store.cancel = func() {}
		if step.CancelInCommit {
			store.cancel = cancel
		}
		var validate func(context.Context) error
		if step.HasValidate {
			validate = func(context.Context) error { return step.Validate.err() }
		}
		commit := func(context.Context) (auth.RolePolicy, error) {
			if step.HasPolicy {
				store.policy = policy(step.Policy)
				return store.policy, step.Commit.err()
			}
			return auth.RolePolicy{}, step.Commit.err()
		}
		var next auth.RolePolicy
		var err error
		switch step.Op {
		case 0:
			store.failure = step.Storage
			if step.HasPolicy {
				store.policy = policy(step.Policy)
			}
		case 1:
			err = a.WithAccess(ctx, step.ActorID, step.ChannelID, auth.Capability(step.Capability), effect)
		case 2:
			err = a.WithPolicy(ctx, effect)
		case 3:
			err = a.TryWithPolicy(effect)
		case 4:
			err = a.WithExclusivePolicy(ctx, func(e *auth.RoleEvaluator) error {
				if step.Nested {
					if nested := a.TryWithPolicy(effect); nested != nil {
						out.Nested = nested.Error()
					}
				}
				return effect(e)
			})
		case 5:
			next, err = a.RolePolicy(ctx)
		case 6:
			next, err = a.ChangeRolePolicy(ctx, step.ActorID, roleChange(step.Change))
		case 7:
			next, err = a.ChangeRolePolicyValidated(ctx, step.ActorID, roleChange(step.Change), validate)
		case 8:
			next, err = a.ChangeLifecyclePolicy(ctx, step.ExpectedRevision, commit)
		case 9:
			next, err = a.ChangeLifecyclePolicyValidated(ctx, step.ExpectedRevision, validate, commit)
		case 10:
			err = a.Reload(ctx)
		case 11:
			var noLiveSession func(int64) bool
			if step.HasNoLiveSession {
				noLiveSession = func(userID int64) bool {
					out.Asked = append(out.Asked, userID)
					return step.NoLiveSession
				}
			}
			err = a.RefreshIfChanged(ctx, step.AdmittedUserID, noLiveSession)
		}
		if err != nil {
			out.Error = err.Error()
			out.Unavailable = errors.Is(err, auth.ErrAuthorizationUnavailable)
		}
		cancel()
		out.Policy = policyOut(next)
		out.Stored = store.policy.Revision
		result = append(result, *out)
	}
	return result, nil
}
