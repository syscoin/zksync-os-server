// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

interface IFrameRecoveryAccount {
    function recoveryModule() external view returns (address);
    function recoveryEpoch() external view returns (uint256);
    function approvalCommitment() external view returns (bytes32);
    function frozen() external view returns (bool);
    function freeze(bytes32 proposal, uint96 readyAt, uint96 recoveryPeriod) external;
    function recover(
        bytes32 nextCommitment,
        uint64 newRotation,
        bytes32 nextApproval,
        uint64 approvalRotation,
        uint256 epoch,
        bytes32 proposal
    ) external;
}

interface IFrameRecoveryPolicy is IFrameRecoveryAccount {
    function requiresSpendingKey() external view returns (bool);
    function protectionDelay() external view returns (uint48);
    function recoveryConsent() external view returns (bytes32);
}

/// @notice A guardian votes with an ordinary transaction from its own account.
/// Recovery replaces the owner and any configured approval key. It cannot submit calls or spend account funds.
contract PaliFrameRecovery {
    IFrameRecoveryPolicy public immutable account;
    uint256 public immutable threshold;
    uint48 public immutable delay;
    uint48 public immutable window;
    mapping(address => bool) private members;

    struct Proposal {
        // Each distinct nonzero guardian address has at most one vote.
        uint160 votes;
        uint96 readyAt;
        uint256 epoch;
        mapping(address => bool) approved;
    }

    mapping(bytes32 => Proposal) private proposals;
    // A restored wallet can rediscover its one-of-one guardian without an
    // event archive. Keep the identity out of the shared runtime bytecode.
    address public singleGuardian;

    // The latest threshold vote must be reviewable after a wallet restore.
    // Its hash, epoch, ready time and policy parameters already exist elsewhere.
    struct Request {
        bytes32 owner;
        bytes32 approver;
        bytes32 salt;
        uint64 ownerRotation;
        uint64 approvalRotation;
        uint96 retireAt;
    }
    Request private current;

    event Voted(bytes32 indexed proposal, address indexed guardian, bytes32 indexed commitment, uint256 epoch);
    event Ready(bytes32 indexed proposal, uint256 readyAt);
    event Recovered(bytes32 indexed proposal, bytes32 indexed commitment);

    error InvalidConfiguration();
    error InactivePolicy();
    error AlreadyVoted();
    error NotGuardian();
    error OutsideRecoveryWindow();

    constructor(address account_, address[] memory guardians, uint256 threshold_, uint48 delay_, uint48 window_) {
        if (account_ == address(0) || threshold_ == 0 || threshold_ > guardians.length || delay_ == 0 || window_ == 0) {
            revert InvalidConfiguration();
        }
        account = IFrameRecoveryPolicy(account_);
        threshold = threshold_;
        delay = delay_;
        window = window_;
        for (uint256 i; i < guardians.length; ++i) {
            address guardian = guardians[i];
            if (guardian == address(0) || guardian == account_ || members[guardian]) revert InvalidConfiguration();
            if (guardians.length == 1) singleGuardian = guardian;
            else members[guardian] = true;
        }
    }

    function isGuardian(address guardian) public view returns (bool) {
        address sole = singleGuardian;
        return sole == address(0) ? members[guardian] : guardian == sole;
    }

    modifier onlyGuardian() {
        if (!isGuardian(msg.sender)) revert NotGuardian();
        _;
    }

    function freeze() external onlyGuardian {
        if (_recoveryModule() != address(this)) revert InactivePolicy();
        bool required = _requiresSpendingKey();
        if (!_frozen()) {
            if (current.owner != 0) delete current;
            current.retireAt = required ? 0 : decisionTime();
        }
        _freeze(0, 0, required);
    }

    function proposalId(
        bytes32 nextCommitment,
        uint64 newRotation,
        bytes32 nextApproval,
        uint64 approvalRotation,
        uint256 epoch,
        bytes32 salt
    ) public view returns (bytes32) {
        return keccak256(
            abi.encode(
                block.chainid,
                address(this),
                address(account),
                nextCommitment,
                newRotation,
                nextApproval,
                approvalRotation,
                epoch,
                salt
            )
        );
    }

    function status(bytes32 proposal) external view returns (uint256 votes, uint256 readyAt) {
        Proposal storage p = proposals[proposal];
        return (p.votes, p.readyAt);
    }

    function currentRequest() external view returns (
        bytes32 nextCommitment, uint64 newRotation, bytes32 nextApproval, uint64 approvalRotation, bytes32 salt
    ) {
        if (_recoveryModule() != address(this) || !_frozen()) return (0, 0, 0, 0, 0);
        Request storage r = current;
        return (r.owner, r.ownerRotation, r.approver, r.approvalRotation, r.salt);
    }

    function currentId(uint256 epoch) private view returns (bytes32) {
        Request storage r = current;
        if (r.owner == 0) return 0;
        return proposalId(r.owner, r.ownerRotation, r.approver, r.approvalRotation, epoch, r.salt);
    }

    /// @notice Required consent has no fallback. The latest threshold request
    /// is discoverable here without invalidating earlier required-mode votes.
    function recoveryState() external view returns (
        uint256 epoch, bytes32 proposal, uint96 retireAt, uint96 approveAt, uint96 fallbackAt, uint96 expiresAt
    ) {
        if (_recoveryModule() != address(this)) return (0, 0, 0, 0, 0, 0);
        epoch = _recoveryEpoch();
        if (!_frozen()) return (epoch, 0, 0, 0, 0, 0);
        proposal = currentId(epoch);
        retireAt = current.retireAt;
        if (proposal != 0) {
            uint96 ready = proposals[proposal].readyAt;
            expiresAt = ready + _window();
            if (!_requiresSpendingKey()) {
                fallbackAt = ready;
                approveAt = ready - _delay();
            }
        }
    }

    function decisionAllowed(uint256 epoch, bytes32 id, uint96 opensAt, bool approve) public view returns (bool) {
        if (
            !installed(epoch) || !_frozen() || _requiresSpendingKey()
                || block.timestamp < opensAt || id != currentId(epoch)
        ) return false;
        if (!approve) return opensAt == current.retireAt;
        uint96 ready = proposals[id].readyAt;
        return id != 0 && opensAt == ready - _delay() && block.timestamp < ready && _recoveryConsent() != id;
    }

    function decisionTime() private view returns (uint96) {
        uint256 decision = block.timestamp + account.protectionDelay();
        if (decision > type(uint96).max) revert OutsideRecoveryWindow();
        return uint96(decision);
    }

    /// @notice Mandatory consent may be recorded during the recovery delay.
    /// Early timeout approval first observes the normal spending delay.
    function readyForConsent(bytes32 proposal) external view returns (bool) {
        Proposal storage p = proposals[proposal];
        uint96 readyAt = p.readyAt;
        if (readyAt == 0 || block.timestamp >= readyAt + _window()) return false;
        if (_requiresSpendingKey()) return installed(p.epoch);
        return decisionAllowed(_recoveryEpoch(), proposal, readyAt - _delay(), true);
    }

    function vote(
        bytes32 nextCommitment,
        uint64 newRotation,
        bytes32 nextApproval,
        uint64 approvalRotation,
        uint256 epoch,
        bytes32 salt
    ) external onlyGuardian {
        if (!installed(epoch)) revert InactivePolicy();
        if (
            nextCommitment == bytes32(0) || newRotation == type(uint64).max || nextCommitment == nextApproval
                || approvalRotation == type(uint64).max || (nextApproval == bytes32(0) && approvalRotation != 0)
                || (nextApproval == bytes32(0)) != (account.approvalCommitment() == bytes32(0))
        ) revert InvalidConfiguration();
        bytes32 id = proposalId(nextCommitment, newRotation, nextApproval, approvalRotation, epoch, salt);
        Proposal storage p = proposals[id];
        // A sole guardian is already identified by the vote count.
        if (singleGuardian == address(0)) {
            if (p.approved[msg.sender]) revert AlreadyVoted();
            p.approved[msg.sender] = true;
        } else if (p.votes != 0) revert AlreadyVoted();
        ++p.votes;
        emit Voted(id, msg.sender, nextCommitment, epoch);
        if (p.votes == threshold) {
            bool required = _requiresSpendingKey();
            uint96 retireAt;
            uint256 readyAt = block.timestamp;
            if (!required) {
                uint96 decision = decisionTime();
                readyAt = decision;
                // No earlier emergency freeze shortens notice of a proposal.
                // A later vote also cannot restart the full-authority exit.
                bool first = !_frozen();
                if (
                    !first && current.owner != 0
                        && block.timestamp < uint256(proposals[currentId(epoch)].readyAt) + _window()
                ) {
                    revert OutsideRecoveryWindow();
                }
                retireAt = first ? decision : current.retireAt;
            }
            readyAt += _delay();
            if (readyAt + _window() > type(uint96).max) revert OutsideRecoveryWindow();
            current = Request(nextCommitment, nextApproval, salt, newRotation, approvalRotation, retireAt);
            p.readyAt = uint96(readyAt);
            // Timeout consent is bound to the current preimage and live account epoch.
            if (required) p.epoch = epoch;
            _freeze(id, p.readyAt, required);
            emit Ready(id, p.readyAt);
        }
    }

    function execute(
        bytes32 nextCommitment,
        uint64 newRotation,
        bytes32 nextApproval,
        uint64 approvalRotation,
        uint256 epoch,
        bytes32 salt
    ) external {
        if (!installed(epoch)) revert InactivePolicy();
        bytes32 id = proposalId(nextCommitment, newRotation, nextApproval, approvalRotation, epoch, salt);
        uint256 readyAt = proposals[id].readyAt;
        if (readyAt == 0 || block.timestamp >= readyAt + _window()) revert OutsideRecoveryWindow();
        if (
            block.timestamp < readyAt
                && (_requiresSpendingKey() || block.timestamp < readyAt - _delay() || _recoveryConsent() != id)
        ) {
            revert OutsideRecoveryWindow();
        }
        if (!_frozen()) revert InactivePolicy();
        account.recover(nextCommitment, newRotation, nextApproval, approvalRotation, epoch, id);
        emit Recovered(id, nextCommitment);
    }

    function _freeze(bytes32 id, uint96 readyAt, bool required) private {
        account.freeze(id, readyAt, required ? _delay() + _window() : 0);
    }

    function installed(uint256 epoch) private view returns (bool) {
        return _recoveryModule() == address(this) && _recoveryEpoch() == epoch;
    }

    // These shared typed reads keep solc from embedding a separate immutable
    // and ABI decoding sequence at each call site in every user's module.
    function _delay() private view returns (uint96) { return delay; }
    function _window() private view returns (uint96) { return window; }

    function _recoveryEpoch() private view returns (uint256) { return account.recoveryEpoch(); }
    function _recoveryModule() private view returns (address) { return account.recoveryModule(); }
    function _requiresSpendingKey() private view returns (bool) { return account.requiresSpendingKey(); }
    function _frozen() private view returns (bool) { return account.frozen(); }
    function _recoveryConsent() private view returns (bytes32) { return account.recoveryConsent(); }
}
