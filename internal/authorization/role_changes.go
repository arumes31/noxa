package authorization

import (
	"cmp"
	"errors"
	"fmt"
	"slices"
)

var (
	ErrRoleForbidden      = errors.New("role change forbidden")
	ErrRoleConflict       = errors.New("authorization revision changed")
	ErrRoleInvalid        = errors.New("invalid role change")
	ErrRolesNotConfigured = errors.New("role authorization is not configured")
	ErrRolesInactive      = errors.New("role authorization is not active")
)

type RoleChangeKind string

const (
	RoleCreate           RoleChangeKind = "role_create"
	RoleUpdate           RoleChangeKind = "role_update"
	RoleDelete           RoleChangeKind = "role_delete"
	RolesReorder         RoleChangeKind = "roles_reorder"
	MemberRolesSet       RoleChangeKind = "member_roles_set"
	ChannelAccessSet     RoleChangeKind = "channel_access_set"
	DefaultMemberRoleSet RoleChangeKind = "default_member_role_set"
	OwnerTransfer        RoleChangeKind = "owner_transfer"
)

// RoleChange describes one atomic operation. Actor identity is supplied by the
// authenticated transport, never taken from this request. RoleCreate's ID is
// allocated by the store; role order is lowest first, including @everyone.
// The native transport alone resolves MemberUniqueID for an online verified
// guest's first MemberRolesSet; UserID must be zero and RoleIDs nonempty.
type RoleChange struct {
	Kind             RoleChangeKind `json:"kind"`
	ExpectedRevision int64          `json:"expected_revision"`
	Role             Role           `json:"role"`
	RoleID           int64          `json:"role_id"`
	RoleIDs          []int64        `json:"role_ids"`
	UserID           int64          `json:"user_id"`
	MemberUniqueID   string         `json:"member_unique_id,omitempty"`
	Channel          ChannelPolicy  `json:"channel"`
	// KeepDeletionProtection is set by transports whose role message cannot
	// carry deletion_protected (gRPC): an update then keeps the stored flag.
	KeepDeletionProtection bool `json:"-"`
}

// ApplyRoleChange checks all authority against the previous snapshot and returns
// a separate validated snapshot. Persistence must serialize read/check/write
// and commit the audit record together with the new revision.
func ApplyRoleChange(p RolePolicy, actorID int64, change RoleChange) (RolePolicy, error) {
	// Live guest enrollment is resolved by the native server/store adapter,
	// never by the generic policy API or an integration transport.
	if change.MemberUniqueID != "" {
		return RolePolicy{}, ErrRoleInvalid
	}
	e, err := NewRoleEvaluator(p)
	if err != nil {
		return RolePolicy{}, fmt.Errorf("invalid current policy: %w", err)
	}
	if change.ExpectedRevision != p.Revision {
		return RolePolicy{}, ErrRoleConflict
	}
	if actorID < 1 {
		return RolePolicy{}, ErrRoleForbidden
	}
	owner := actorID == p.OwnerID
	next := cloneRolePolicy(p)
	if change.Kind != ChannelAccessSet && !e.Evaluate(actorID, 0, ManageRoles).Allowed {
		return RolePolicy{}, ErrRoleForbidden
	}
	switch change.Kind {
	case RoleCreate:
		if change.Role.ID < 1 || len(p.Roles) >= 250 {
			return RolePolicy{}, ErrRoleInvalid
		}
		if _, exists := e.roles[change.Role.ID]; exists {
			return RolePolicy{}, ErrRoleInvalid
		}
		if !owner && e.HighestRole(actorID) == 0 {
			return RolePolicy{}, ErrRoleForbidden
		}
		if !canGrantCapabilities(e, actorID, 0, change.Role.Permissions) {
			return RolePolicy{}, ErrRoleForbidden
		}
		// Insert below all existing assigned roles, preserving their relative order.
		for i := range next.Roles {
			if next.Roles[i].Position > 0 {
				next.Roles[i].Position++
			}
		}
		r := change.Role
		if r.DeletionProtected && !owner {
			return RolePolicy{}, ErrRoleForbidden
		}
		if slices.Contains(r.Permissions, Administrator) {
			r.DeletionProtected = true
		}
		r.IconImage = cloneRoleIcon(r.IconImage)
		r.Position = 1
		r.Permissions = slices.Clone(r.Permissions)
		next.Roles = append(next.Roles, r)
	case RoleUpdate:
		old, exists := e.roles[change.Role.ID]
		if !exists || change.Role.Position != old.Position {
			return RolePolicy{}, ErrRoleInvalid
		}
		if !e.CanManageRole(actorID, old.ID) {
			return RolePolicy{}, ErrRoleForbidden
		}
		if change.KeepDeletionProtection {
			change.Role.DeletionProtected = old.DeletionProtected
		}
		if old.DeletionProtected != change.Role.DeletionProtected && !owner {
			return RolePolicy{}, ErrRoleForbidden
		}
		if !canGrantCapabilities(e, actorID, 0, addedCapabilities(old.Permissions, change.Role.Permissions)) {
			return RolePolicy{}, ErrRoleForbidden
		}
		if old.ID == p.EveryoneID && change.Role.Name != "@everyone" {
			return RolePolicy{}, ErrRoleInvalid
		}
		if change.Role.IconImage == nil {
			change.Role.IconImage = old.IconImage
		}
		change.Role.IconImage = cloneRoleIcon(change.Role.IconImage)
		for i := range next.Roles {
			if next.Roles[i].ID == old.ID {
				next.Roles[i] = change.Role
				next.Roles[i].Permissions = slices.Clone(change.Role.Permissions)
			}
		}
		if added := addedCapabilities(old.Permissions, change.Role.Permissions); !owner && len(added) > 0 {
			candidate, err := NewRoleEvaluator(next)
			if err != nil {
				return RolePolicy{}, fmt.Errorf("%w: %v", ErrRoleInvalid, err)
			}
			changed := map[int64]bool{old.ID: true}
			seenSets := make(map[string]bool)
			checkTarget := func(userID int64, roleIDs []int64) error {
				sorted := slices.Clone(roleIDs)
				slices.Sort(sorted)
				key := fmt.Sprint(sorted)
				if seenSets[key] {
					return nil
				}
				seenSets[key] = true
				return authorizeMemberChannelGains(e, candidate, actorID, userID, changed)
			}
			if old.ID == p.EveryoneID {
				if err := checkTarget(0, nil); err != nil {
					return RolePolicy{}, err
				}
			}
			for _, m := range p.Members {
				if old.ID != p.EveryoneID && !slices.Contains(m.RoleIDs, old.ID) {
					continue
				}
				if err := checkTarget(m.UserID, m.RoleIDs); err != nil {
					return RolePolicy{}, err
				}
			}
		}
	case RoleDelete:
		if e.roles[change.RoleID].DeletionProtected {
			return RolePolicy{}, ErrRoleForbidden
		}
		if change.RoleID == p.EveryoneID {
			return RolePolicy{}, ErrRoleInvalid
		}
		if !e.CanManageRole(actorID, change.RoleID) {
			return RolePolicy{}, ErrRoleForbidden
		}
		next.Roles = slices.DeleteFunc(next.Roles, func(r Role) bool { return r.ID == change.RoleID })
		slices.SortFunc(next.Roles, func(a, b Role) int { return cmp.Compare(a.Position, b.Position) })
		for i := range next.Roles {
			next.Roles[i].Position = i
		}
		for i := range next.Members {
			next.Members[i].RoleIDs = slices.DeleteFunc(next.Members[i].RoleIDs, func(id int64) bool { return id == change.RoleID })
		}
		for i := range next.Channels {
			next.Channels[i].Overrides = slices.DeleteFunc(next.Channels[i].Overrides, func(o RoleOverride) bool { return o.RoleID == change.RoleID })
		}
		if next.DefaultMemberRoleID == change.RoleID {
			next.DefaultMemberRoleID = 0
		}
		// Deleting a role removes its denying channel overrides, which can give
		// its members (the actor included) channel capabilities, exactly as
		// removing the role from each of them would.
		if !owner && roleHasDenyOverride(p, change.RoleID) {
			candidate, err := NewRoleEvaluator(next)
			if err != nil {
				return RolePolicy{}, fmt.Errorf("%w: %v", ErrRoleInvalid, err)
			}
			changed := map[int64]bool{change.RoleID: true}
			for _, m := range p.Members {
				if !slices.Contains(m.RoleIDs, change.RoleID) {
					continue
				}
				if err := authorizeMemberChannelGains(e, candidate, actorID, m.UserID, changed); err != nil {
					return RolePolicy{}, err
				}
			}
		}
	case RolesReorder:
		if len(change.RoleIDs) != len(p.Roles) || len(change.RoleIDs) == 0 || change.RoleIDs[0] != p.EveryoneID {
			return RolePolicy{}, ErrRoleInvalid
		}
		seen := map[int64]bool{}
		for position, id := range change.RoleIDs {
			r, exists := e.roles[id]
			if !exists || seen[id] {
				return RolePolicy{}, ErrRoleInvalid
			}
			seen[id] = true
			if !owner && r.Position != position && (!e.CanManageRole(actorID, id) || position >= e.HighestRole(actorID)) {
				return RolePolicy{}, ErrRoleForbidden
			}
			for i := range next.Roles {
				if next.Roles[i].ID == id {
					next.Roles[i].Position = position
				}
			}
		}
	case MemberRolesSet:
		if change.UserID < 1 {
			return RolePolicy{}, ErrRoleInvalid
		}
		if !e.CanManageMember(actorID, change.UserID) {
			return RolePolicy{}, ErrRoleForbidden
		}
		// Bound and deduplicate the request before any comparison so validation
		// work stays linear while the shared authorization gate is held.
		if len(change.RoleIDs) > len(p.Roles) {
			return RolePolicy{}, ErrRoleInvalid
		}
		requested := make(map[int64]bool, len(change.RoleIDs))
		for _, id := range change.RoleIDs {
			if requested[id] {
				return RolePolicy{}, ErrRoleInvalid
			}
			requested[id] = true
		}
		old := e.members[change.UserID]
		current := make(map[int64]bool, len(old))
		for _, id := range old {
			current[id] = true
		}
		changed := map[int64]bool{}
		for _, id := range append(slices.Clone(old), change.RoleIDs...) {
			if current[id] == requested[id] {
				continue
			}
			changed[id] = true
			if !e.CanManageRole(actorID, id) {
				return RolePolicy{}, ErrRoleForbidden
			}
			if requested[id] && !canGrantCapabilities(e, actorID, 0, e.roles[id].Permissions) {
				return RolePolicy{}, ErrRoleForbidden
			}
		}
		next.Members = slices.DeleteFunc(next.Members, func(m RoleMember) bool { return m.UserID == change.UserID })
		if len(change.RoleIDs) > 0 {
			next.Members = append(next.Members, RoleMember{UserID: change.UserID, RoleIDs: slices.Clone(change.RoleIDs)})
		}
		if len(changed) > 0 && !owner {
			candidate, err := NewRoleEvaluator(next)
			if err != nil {
				return RolePolicy{}, fmt.Errorf("%w: %v", ErrRoleInvalid, err)
			}
			if err := authorizeMemberChannelGains(e, candidate, actorID, change.UserID, changed); err != nil {
				return RolePolicy{}, err
			}
		}
	case OwnerTransfer:
		if !owner {
			return RolePolicy{}, ErrRoleForbidden
		}
		if change.UserID < 1 || change.UserID == p.OwnerID {
			return RolePolicy{}, ErrRoleInvalid
		}
		// Persistence verifies the target is a registered account in the same
		// transaction. Existing role assignments remain unchanged.
		next.OwnerID = change.UserID
	case DefaultMemberRoleSet:
		if !owner {
			return RolePolicy{}, ErrRoleForbidden
		}
		next.DefaultMemberRoleID = change.RoleID
	case ChannelAccessSet:
		old, exists := e.channels[change.Channel.ChannelID]
		if !exists {
			return RolePolicy{}, ErrRoleInvalid
		}
		if old.ParentID > 0 && !e.Evaluate(actorID, old.ParentID, ViewChannel).Allowed {
			// The management projection flattens a hidden parent. Access edits
			// preserve its actual parent; this operation never reparents channels.
			if change.Channel.ParentID != 0 {
				return RolePolicy{}, ErrRoleInvalid
			}
			change.Channel.ParentID = old.ParentID
		} else if old.ParentID != change.Channel.ParentID {
			return RolePolicy{}, ErrRoleInvalid
		}
		if !e.Evaluate(actorID, old.ChannelID, ManageChannelAccess).Allowed {
			return RolePolicy{}, ErrRoleForbidden
		}
		// Lifecycle markers belong to the persisted channel, never to an ACL draft.
		change.Channel.SystemKind = old.SystemKind
		for i := range next.Channels {
			if next.Channels[i].ChannelID == old.ChannelID {
				next.Channels[i] = change.Channel
				next.Channels[i].Overrides = slices.Clone(change.Channel.Overrides)
			}
		}
		// Resolve sync before authorizing changes: switching sync can add or
		// remove inherited grants just as an explicit override edit can.
		candidate, err := NewRoleEvaluator(next)
		if err != nil {
			return RolePolicy{}, fmt.Errorf("%w: %v", ErrRoleInvalid, err)
		}
		if err := authorizeChangedChannelAccess(e, candidate, actorID); err != nil {
			return RolePolicy{}, err
		}
	default:
		return RolePolicy{}, ErrRoleInvalid
	}
	next.Revision++
	slices.SortFunc(next.Roles, func(a, b Role) int { return cmp.Compare(a.Position, b.Position) })
	if _, err := NewRoleEvaluator(next); err != nil {
		return RolePolicy{}, fmt.Errorf("%w: %v", ErrRoleInvalid, err)
	}
	return next, nil
}

func canGrantCapabilities(e *RoleEvaluator, actorID, channelID int64, capabilities []Capability) bool {
	for _, c := range capabilities {
		if c == Administrator && actorID != e.policy.OwnerID {
			return false
		}
		if !e.Evaluate(actorID, channelID, c).Allowed {
			return false
		}
	}
	return true
}

// A parent edit also changes its synced descendants. Check every changed
// effective policy against the actor's pre-change authority, including cases
// where the edited parent itself is allowed but a descendant is not.
func authorizeChangedChannelAccess(before, after *RoleEvaluator, actorID int64) error {
	if actorID == before.policy.OwnerID {
		return nil
	}
	groups := before.roleSetGroups()
	for id := range after.channels {
		oldOverrides, newOverrides := before.effectiveOverrides(id), after.effectiveOverrides(id)
		if err := authorizeOverrideChanges(before, actorID, id, oldOverrides, newOverrides); err != nil {
			return err
		}
		if err := authorizeOverrideGains(before, after, actorID, id, id, groups, oldOverrides, newOverrides); err != nil {
			return err
		}
	}
	return nil
}

// roleSetGroups groups users whose capabilities are the same wherever no
// override names them: user 0 (guests and members without roles) and the
// members of each distinct set of roles. The owner holds everything already.
func (e *RoleEvaluator) roleSetGroups() [][]int64 {
	groups := [][]int64{{0}}
	index := map[string]int{}
	for id, roles := range e.members {
		if id == e.policy.OwnerID {
			continue
		}
		key := fmt.Sprint(roles)
		i, ok := index[key]
		if !ok {
			i, index[key] = len(groups), len(groups)
			groups = append(groups, nil)
		}
		groups[i] = append(groups[i], id)
	}
	return groups
}

// authorizeOverrideGains rejects an override change through which anyone gains
// a channel capability the actor cannot use there. authorizeOverrideChanges
// checks only the capability each override names, but one override can make
// dependent grants effective (an allowed ViewChannel unlocks an existing
// ReadHistory). A new channel is compared with its parent (oldChannel).
// groups comes from roleSetGroups: every user an override names is checked,
// and for each group one member that none names.
func authorizeOverrideGains(before, after *RoleEvaluator, actorID, oldChannel, newChannel int64, groups [][]int64, oldOverrides, newOverrides []RoleOverride) error {
	if actorID == before.policy.OwnerID || slices.Equal(oldOverrides, newOverrides) {
		return nil
	}
	named := map[int64]bool{}
	var subjects []int64
	for _, override := range append(slices.Clone(oldOverrides), newOverrides...) {
		if override.UserID > 0 && !named[override.UserID] {
			named[override.UserID] = true
			subjects = append(subjects, override.UserID)
		}
	}
	for _, group := range groups {
		if i := slices.IndexFunc(group, func(id int64) bool { return !named[id] }); i >= 0 {
			subjects = append(subjects, group[i])
		}
	}
	for _, info := range Capabilities() {
		if !info.Channel || before.Evaluate(actorID, oldChannel, info.Key).Allowed {
			continue
		}
		for _, subject := range subjects {
			if !before.Evaluate(subject, oldChannel, info.Key).Allowed && after.Evaluate(subject, newChannel, info.Key).Allowed {
				return ErrRoleForbidden
			}
		}
	}
	return nil
}

func authorizeOverrideChanges(before *RoleEvaluator, actorID, channelID int64, oldOverrides, newOverrides []RoleOverride) error {
	if actorID == before.policy.OwnerID || slices.Equal(oldOverrides, newOverrides) {
		return nil
	}
	oldSet := make(map[RoleOverride]bool, len(oldOverrides))
	for _, override := range oldOverrides {
		oldSet[override] = true
	}
	newSet := make(map[RoleOverride]bool, len(newOverrides))
	for _, override := range newOverrides {
		newSet[override] = true
	}
	for _, override := range append(slices.Clone(oldOverrides), newOverrides...) {
		if oldSet[override] && newSet[override] {
			continue
		}
		if !before.Evaluate(actorID, channelID, ManageChannelAccess).Allowed || !before.Evaluate(actorID, channelID, override.Capability).Allowed {
			return ErrRoleForbidden
		}
		if override.RoleID != 0 && !before.CanManageChannelRole(actorID, channelID, override.RoleID) {
			return ErrRoleForbidden
		}
		if override.UserID != 0 && !before.CanManageMember(actorID, override.UserID) {
			return ErrRoleForbidden
		}
	}
	return nil
}

// authorizeMemberChannelGains rejects role membership changes that give the
// target a channel capability through channel overrides of a changed role (an
// allowing override on an added role, or a denying override on a removed role)
// that the actor cannot use in that channel. Every channel capability is
// compared in each affected channel, because one override can make dependent
// grants effective (an allowed ViewChannel unlocks an existing ReadHistory).
// Server-wide grants are checked separately.
func authorizeMemberChannelGains(before, after *RoleEvaluator, actorID, targetID int64, changed map[int64]bool) error {
	if actorID == before.policy.OwnerID {
		return nil
	}
	var channelCapabilities []Capability
	channelCapSet := map[Capability]bool{}
	for _, info := range Capabilities() {
		if info.Channel {
			channelCapabilities = append(channelCapabilities, info.Key)
			channelCapSet[info.Key] = true
		}
	}
	// A role carrying server-wide channel permissions (or added via RoleUpdate)
	// can grant access in channels without any override naming that role.
	checkAllChannels := false
	for roleID := range changed {
		if roleID == before.policy.EveryoneID || slices.Contains(after.members[targetID], roleID) {
			for _, capKey := range after.roles[roleID].Permissions {
				if channelCapSet[capKey] || capKey == Administrator {
					checkAllChannels = true
					break
				}
			}
		}
		if checkAllChannels {
			break
		}
	}
	for id := range after.channels {
		affected := checkAllChannels
		if !affected {
			// A deleted role's overrides exist only before the change.
			for _, override := range append(slices.Clone(before.effectiveOverrides(id)), after.effectiveOverrides(id)...) {
				if changed[override.RoleID] {
					affected = true
					break
				}
			}
		}
		if !affected {
			continue
		}
		for _, capability := range channelCapabilities {
			if before.Evaluate(targetID, id, capability).Allowed || !after.Evaluate(targetID, id, capability).Allowed {
				continue
			}
			if !before.Evaluate(actorID, id, capability).Allowed {
				return ErrRoleForbidden
			}
		}
	}
	return nil
}

func roleHasDenyOverride(p RolePolicy, roleID int64) bool {
	for _, ch := range p.Channels {
		for _, o := range ch.Overrides {
			if o.RoleID == roleID && o.Effect == Deny {
				return true
			}
		}
	}
	return false
}

func addedCapabilities(before, after []Capability) []Capability {
	var added []Capability
	for _, c := range after {
		if !slices.Contains(before, c) {
			added = append(added, c)
		}
	}
	return added
}

func (e *RoleEvaluator) effectiveOverrides(channelID int64) []RoleOverride {
	ch := e.channels[channelID]
	for ch.Synced && ch.ParentID != 0 {
		ch = e.channels[ch.ParentID]
	}
	return ch.Overrides
}

func cloneRolePolicy(p RolePolicy) RolePolicy {
	p.Roles = slices.Clone(p.Roles)
	for i := range p.Roles {
		p.Roles[i].Permissions = slices.Clone(p.Roles[i].Permissions)
		p.Roles[i].IconImage = cloneRoleIcon(p.Roles[i].IconImage)
	}
	p.Members = slices.Clone(p.Members)
	for i := range p.Members {
		p.Members[i].RoleIDs = slices.Clone(p.Members[i].RoleIDs)
	}
	p.Channels = slices.Clone(p.Channels)
	for i := range p.Channels {
		p.Channels[i].Overrides = slices.Clone(p.Channels[i].Overrides)
	}
	return p
}
