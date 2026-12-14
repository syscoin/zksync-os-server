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

/// @notice A guardian votes with an ordinary transaction from its own account.
/// Recovery replaces the owner and any configured approval key. It cannot submit calls or spend account funds.
contract PaliFrameRecovery {
    IFrameRecoveryAccount public immutable account;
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
        account = IFrameRecoveryAccount(account_);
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
        account.freeze(bytes32(0), 0, uint96(delay) + window);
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

    /// @notice Consent can be recorded during the delay, but expires with the proposal.
    function readyForConsent(bytes32 proposal) external view returns (bool) {
        Proposal storage p = proposals[proposal];
        uint256 readyAt = p.readyAt;
        return readyAt != 0 && block.timestamp < readyAt + window && installed(p.epoch);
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
        if (p.approved[msg.sender]) revert AlreadyVoted();
        p.approved[msg.sender] = true;
        ++p.votes;
        emit Voted(id, msg.sender, nextCommitment, epoch);
        if (p.votes == threshold) {
            uint256 readyAt = block.timestamp + delay;
            if (readyAt > type(uint96).max) revert OutsideRecoveryWindow();
            p.readyAt = uint96(readyAt);
            p.epoch = epoch;
            account.freeze(id, p.readyAt, uint96(delay) + window);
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
        if (readyAt == 0 || block.timestamp < readyAt || block.timestamp >= readyAt + window) {
            revert OutsideRecoveryWindow();
        }
        if (!account.frozen()) revert InactivePolicy();
        account.recover(nextCommitment, newRotation, nextApproval, approvalRotation, epoch, id);
        emit Recovered(id, nextCommitment);
    }

    function installed(uint256 epoch) private view returns (bool) {
        return account.recoveryModule() == address(this) && account.recoveryEpoch() == epoch;
    }
}
