// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {InvalidProof} from "era/common/L1ContractErrors.sol";
import {Test} from "forge-std/Test.sol";
import {ERC1967Proxy} from "@openzeppelin/contracts-v4/proxy/ERC1967/ERC1967Proxy.sol";
import {
    GateMessenger,
    GatePriorityCheckpoint,
    ServiceMessageVerifierMockV1,
    RootDrawHub,
    Settlement,
    Timelock
} from "./Fixtures.sol";
import {ZKsyncOSGkrVerifier, ISyscoinProofIndex} from "era/state-transition/verifiers/ZKsyncOSGkrVerifier.sol";
import {ZkSysRootServiceMessageSinkV1, ZkSysNativeRootDrawV1} from "contracts/src/zksys/ZkSysRootServiceV1.sol";
import {ZkSysPriorityGuardV1, IZkSysPriorityMailboxV1} from "contracts/src/zksys/ZkSysPriorityGuardV1.sol";
import {ZkSysProofGateV1} from "contracts/src/zksys/ZkSysProofGateV1.sol";
import {ZkSysMembershipRegistry} from "contracts/src/zksys/ZkSysMembershipRegistry.sol";
import {ZkSysRewardWeightRegistry} from "contracts/src/zksys/ZkSysRewardWeightRegistry.sol";
import {SyscoinZKSYSToken} from "contracts/src/zksys/SyscoinZKSYSToken.sol";
import {
    ZkSysIssuer,
    IZkSysMintableToken,
    IZkSysRewardWeightSource,
    IZkSysProverServiceSource
} from "contracts/src/zksys/ZkSysIssuer.sol";
import {ZkSysProverServiceRegistryV1} from "contracts/src/zksys/ZkSysProverServiceRegistryV1.sol";
import {ZkSysWrapperCoordinatorV1} from "contracts/src/zksys/ZkSysWrapperCoordinatorV1.sol";
import {
    ZkSysAcceptedServiceReceiverV1,
    ZkSysQualifiedRosterReceiverV1,
    IZkSysChildMailboxV1,
    ServiceMessageProofV1
} from "contracts/src/zksys/ZkSysServiceMessageReceiversV1.sol";
import {
    AcceptedPackageV1,
    DutySuccessV1,
    ProverSubscriptionV1,
    WrapperCandidateV1,
    IZkSysAuthenticatedRootSourceV1,
    ZkSysServiceTypesV1
} from "contracts/src/zksys/ZkSysServiceTypesV1.sol";

/// @dev Executor, adapter, proof gate, approval, outbox, direct receiver and accounting are real.
/// Committed batch fixtures, NEVM receipt responses, timelock and cross-chain transport are simulated.
contract DirectServiceTest is Test {
    uint256 private constant CHILD = 5757;
    uint256 private constant NEVM = 57;
    uint256 private constant START = 10_000;
    uint256 private constant PERIOD = 1 days;
    uint256 private constant SEQUENCER_KEY = 777;
    uint256 private constant ALICE_KEY = 11;
    uint256 private constant OPERATOR_KEY = 12;
    uint256 private constant BOB_KEY = 21;
    bytes32 private constant POLICY = keccak256("lifecycle-policy");
    address private constant BENEFICIARY = address(0xBEEF);

    ZKsyncOSGkrVerifier private verifier;
    Settlement private settlement;
    Timelock private timelock;
    ZkSysRootServiceMessageSinkV1 private sink;
    ZkSysProofGateV1.StoredBatch private last;

    ZkSysProofGateV1 private gate;
    ZkSysMembershipRegistry private membership;
    ZkSysRewardWeightRegistry private weights;
    SyscoinZKSYSToken private token;
    ZkSysIssuer private issuer;
    ZkSysProverServiceRegistryV1 private service;
    ZkSysAcceptedServiceReceiverV1 private acceptedReceiver;
    ZkSysQualifiedRosterReceiverV1 private rosterReceiver;
    ZkSysWrapperCoordinatorV1 private coordinator;
    ZkSysNativeRootDrawV1 private drawSource;
    RootDrawHub private hub;
    ServiceMessageVerifierMockV1 private mailbox;
    bytes32 private subscriptionHash;
    bytes32 private rosterRoot;
    WrapperCandidateV1 private candidate;
    bytes32[] private candidateProof;
    AcceptedPackageV1 private accepted;
    DutySuccessV1[] private duties;
    ZkSysProofGateV1.BatchOutput[] private outputs;
    bytes private proofData;

    function setUp() public {
        vm.warp(1_000);
        vm.chainId(NEVM);
        verifier = new ZKsyncOSGkrVerifier(0xa196a2e7fa56dd0f91c98effca10f43a08c8e30c3823f02983763345726c3ecd);
        settlement = new Settlement(verifier);
        timelock = new Timelock();
        settlement.allow(address(timelock));
        hub = new RootDrawHub();
        GatePriorityCheckpoint checkpoint = new GatePriorityCheckpoint(POLICY);
        address predictedGate = vm.computeCreateAddress(address(this), vm.getNonce(address(this)) + 2);
        address predictedReceiver = vm.computeCreateAddress(address(this), vm.getNonce(address(this)) + 3);
        ZkSysPriorityGuardV1 guard = new ZkSysPriorityGuardV1(
            predictedGate, IZkSysPriorityMailboxV1(address(settlement)), checkpoint, POLICY, 100, 600, 64
        );
        sink = new ZkSysRootServiceMessageSinkV1(
            ZkSysRootServiceMessageSinkV1.Configuration(
                predictedGate, hub, CHILD, address(settlement), CHILD, predictedReceiver, POLICY
            )
        );
        gate = new ZkSysProofGateV1(
            settlement, timelock, vm.addr(SEQUENCER_KEY), POLICY, verifier.verificationKeyHash(), guard, sink
        );
        assertEq(address(gate), predictedGate);
        timelock.bind(address(gate));
        vm.chainId(CHILD);
        // Receiver + messenger + mailbox + four pairs of accounting proxies and implementations.
        address predictedRegistry = vm.computeCreateAddress(address(this), vm.getNonce(address(this)) + 11);
        acceptedReceiver =
            new ZkSysAcceptedServiceReceiverV1(address(sink), ZkSysProverServiceRegistryV1(predictedRegistry));
        assertEq(address(acceptedReceiver), predictedReceiver);
        GateMessenger messenger = new GateMessenger();
        vm.etch(address(0x8008), address(messenger).code);
        mailbox = new ServiceMessageVerifierMockV1();

        vm.chainId(CHILD);
        _deployAccounting();
        service = new ZkSysProverServiceRegistryV1(
            ZkSysProverServiceRegistryV1.Configuration({
                membershipRegistry: membership,
                issuer: address(issuer),
                acceptanceSource: address(acceptedReceiver),
                settlementChainAddress: address(settlement),
                policyHash: POLICY,
                firstServicePeriod: 0,
                receiptGraceSeconds: 100,
                membershipMaxAgeSeconds: 1_000_000,
                rosterPublicationLeadSeconds: 100,
                dutiesPerRound: 2,
                gatewayChainId: 0,
                gatewayChainAddress: address(0),
                gatewayVkHash: bytes32(0),
                sharedSequencer: vm.addr(SEQUENCER_KEY)
            })
        );
        assertEq(address(service), predictedRegistry);
        issuer.configureServiceAccounting(IZkSysProverServiceSource(address(service)), 0);
        _installSenior(vm.addr(ALICE_KEY));
        _installSenior(vm.addr(BOB_KEY));
        subscriptionHash = _subscribe(ALICE_KEY, OPERATOR_KEY);
        _subscribe(BOB_KEY, 22);
    }

    function _deployAccounting() private {
        token = SyscoinZKSYSToken(
            address(
                new ERC1967Proxy(
                    address(new SyscoinZKSYSToken()),
                    abi.encodeCall(SyscoinZKSYSToken.initialize, ("ZKSYS", "ZKSYS", uint8(18), address(this)))
                )
            )
        );
        membership = ZkSysMembershipRegistry(
            address(
                new ERC1967Proxy(
                    address(new ZkSysMembershipRegistry()),
                    abi.encodeCall(ZkSysMembershipRegistry.initialize, (address(this), address(0xA11CE)))
                )
            )
        );
        weights = ZkSysRewardWeightRegistry(
            address(
                new ERC1967Proxy(
                    address(new ZkSysRewardWeightRegistry()),
                    abi.encodeCall(ZkSysRewardWeightRegistry.initialize, (address(this), membership, uint256(1)))
                )
            )
        );
        issuer = ZkSysIssuer(
            address(
                new ERC1967Proxy(
                    address(new ZkSysIssuer()),
                    abi.encodeCall(
                        ZkSysIssuer.initialize,
                        (
                            IZkSysMintableToken(address(token)),
                            IZkSysRewardWeightSource(address(weights)),
                            address(this),
                            START,
                            PERIOD,
                            uint256(365)
                        )
                    )
                )
            )
        );
        weights.setWeightReceiver(issuer);
        membership.setSentryNodeReceiver(weights);
        token.grantRole(token.MINTER_ROLE(), address(issuer));
    }

    function _installSenior(address account) private {
        ZkSysMembershipRegistry.SentryNodeUpdate[] memory updates = new ZkSysMembershipRegistry.SentryNodeUpdate[](1);
        updates[0] = ZkSysMembershipRegistry.SentryNodeUpdate(account, 1_000, uint128(135_000 ether));
        address alias_ = membership.aliasedL1RegistryBridge();
        vm.prank(alias_);
        membership.applyL1SentryNodeUpdates(updates, 211_240, uint64(block.timestamp));
        weights.activatePendingWeightFor(account);
    }

    function _subscribe(uint256 accountKey, uint256 operatorKey) private returns (bytes32) {
        ProverSubscriptionV1 memory sub = ProverSubscriptionV1({
            account: vm.addr(accountKey),
            operator: vm.addr(operatorKey),
            beneficiary: BENEFICIARY,
            sequencer: vm.addr(SEQUENCER_KEY),
            firstPeriod: 0,
            lastPeriod: 3,
            nonce: 0,
            services: 3
        });
        bytes32 digest = service.subscriptionDigest(sub);
        return service.subscribe(sub, _sign(accountKey, digest), _sign(operatorKey, digest));
    }

    function _sign(uint256 key, bytes32 digest) private pure returns (bytes memory) {
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(key, digest);
        return abi.encodePacked(r, s, v);
    }

    function _hashOutput(ZkSysProofGateV1.BatchOutput memory o) private pure returns (bytes32) {
        return keccak256(
            abi.encodePacked(
                o.firstBlockTimestamp,
                o.lastBlockTimestamp,
                o.daScheme,
                o.daCommitment,
                o.l1TxCount,
                o.l2TxCount,
                o.priorityOperationsHash,
                o.l2LogsRoot,
                o.upgradeTxHash,
                o.dependencyRootsRollingHash,
                o.settlementChainId
            )
        );
    }

    function _buildPackage(uint64 from) private {
        delete outputs;
        delete duties;
        ZkSysProofGateV1.StoredBatch memory previous = last;
        ZkSysProofGateV1.StoredBatch[] memory batches = new ZkSysProofGateV1.StoredBatch[](1);
        ZkSysProofGateV1.BatchOutput memory output;
        output.firstBlockTimestamp = uint64(block.timestamp);
        output.lastBlockTimestamp = uint64(block.timestamp);
        output.l2TxCount = 1;
        output.daScheme = 5;
        output.settlementChainId = NEVM;
        output.priorityOperationsHash = keccak256("");
        outputs.push(output);
        batches[0].batchNumber = from;
        batches[0].batchHash = keccak256(abi.encode("state", from));
        batches[0].commitment = _hashOutput(output);
        batches[0].priorityOperationsHash = output.priorityOperationsHash;
        DutySuccessV1 memory duty;
        duty.account = vm.addr(ALICE_KEY);
        duty.subscriptionHash = subscriptionHash;
        duty.batchNumber = from;
        duty.statementHash = keccak256(
            abi.encodePacked(previous.batchHash, batches[0].batchHash, gate.chainConfigHash(), batches[0].commitment)
        );
        duty.receiptId = keccak256(abi.encode(verifier.RECURSION_HASH(), duty.statementHash));
        duty.transactionCount = 1;
        duty.slot = uint16((from - 1) % 2);
        duty.attempt = 1;
        duty.assignmentId = keccak256(abi.encode("assignment", from));
        vm.chainId(CHILD);
        duty.operatorSignature = _sign(OPERATOR_KEY, service.dutyDigest(duty));
        vm.chainId(NEVM);
        duties.push(duty);
        last = batches[0];
        uint256[] memory proof = new uint256[](0);
        proofData = bytes.concat(hex"01", abi.encode(previous, batches, proof));
        delete accepted;
        accepted.domainVersion = 1;
        accepted.policyHash = POLICY;
        accepted.chainId = CHILD;
        accepted.chainAddress = address(settlement);
        accepted.parent = gate.lastAcceptedPackage();
        accepted.batchFrom = from;
        accepted.batchTo = from;
        accepted.protocolVersion = 33;
        accepted.vkHash = verifier.verificationKeyHash();
        accepted.manifestHash = keccak256(abi.encode("manifest", from));
        accepted.reportHash = ZkSysServiceTypesV1.hashReport(duties);
        accepted.proofHash = keccak256(proofData);
        accepted.sequencer = vm.addr(SEQUENCER_KEY);
        accepted.sequencerBeneficiary = address(999);
        settlement.commit(proofData);
        bytes32 id = duties[0].receiptId;
        vm.mockCall(address(0x67), abi.encodeCall(ISyscoinProofIndex.receipt, (id)), abi.encode(id));
        if (!gate.serviceActive()) {
            AcceptedPackageV1 memory proposed = accepted;
            proposed.proofHash = bytes32(0);
            vm.prank(vm.addr(SEQUENCER_KEY));
            gate.openBootstrapPackage(proposed);
        }
    }

    function _messageProof() private pure returns (ServiceMessageProofV1 memory) {
        return ServiceMessageProofV1(1, 0, 0, new bytes32[](0));
    }

    function _deliver() private {
        assertEq(hub.chainId(), CHILD);
        assertEq(hub.recipient(), address(acceptedReceiver));
        bytes memory data = hub.payload();
        vm.chainId(CHILD);
        address alias_ = acceptedReceiver.aliasedRootMessageSink();
        (bool ok,) = address(acceptedReceiver).call(data);
        assertFalse(ok);
        for (uint256 i; i < 2; ++i) {
            vm.prank(alias_);
            (bool delivered,) = address(acceptedReceiver).call(data);
            assertTrue(delivered);
        }
    }

    function _relayAccepted(bool bootstrap) private {
        sink.relayAccepted(accepted, duties, bootstrap, 500_000, 800, address(this));
        _deliver();
    }

    function _qualify() private {
        for (uint64 i = 1; i <= 2; ++i) {
            vm.chainId(NEVM);
            _buildPackage(i);
            gate.submitBootstrap(
                accepted, duties, outputs, proofData, _sign(SEQUENCER_KEY, gate.bootstrapDigest(accepted))
            );
            _relayAccepted(true);
        }
        assertEq(service.qualifiedBonusWeight(vm.addr(ALICE_KEY), 0), 35_000 ether);
        assertEq(service.qualifiedBonusWeight(vm.addr(BOB_KEY), 0), 0);
        assertEq(service.totalAdmittedBonusWeight(0), 0);
    }

    function _prepareRosterAndDraw() private {
        vm.chainId(CHILD);
        vm.warp(START - 100);
        candidate = WrapperCandidateV1(0, vm.addr(ALICE_KEY), vm.addr(OPERATOR_KEY), BENEFICIARY);
        WrapperCandidateV1[] memory candidates = new WrapperCandidateV1[](1);
        candidates[0] = candidate;
        rosterRoot = service.publishRosterPage(0, candidates);
        bytes memory actualRosterMessage = GateMessenger(address(0x8008)).lastMessage();
        vm.chainId(NEVM);
        rosterReceiver = new ZkSysQualifiedRosterReceiverV1(
            ZkSysQualifiedRosterReceiverV1.Configuration({
                childChainId: CHILD,
                childRegistry: address(service),
                messageSender: address(service),
                childMailbox: IZkSysChildMailboxV1(address(mailbox)),
                policyHash: POLICY,
                startTime: START,
                periodSeconds: PERIOD,
                firstServicePeriod: 0
            })
        );
        mailbox.expectMessage(0, 1, 0, 0, address(service), actualRosterMessage);
        rosterReceiver.relayRoster(0, rosterRoot, 1, _messageProof());
        address predictedCoordinator = vm.computeCreateAddress(address(this), vm.getNonce(address(this)) + 1);
        drawSource = new ZkSysNativeRootDrawV1(predictedCoordinator, 3, 2);
        coordinator = new ZkSysWrapperCoordinatorV1(
            ZkSysWrapperCoordinatorV1.Configuration({
                acceptanceGate: address(gate),
                rootSource: IZkSysAuthenticatedRootSourceV1(address(drawSource)),
                rosterSource: rosterReceiver,
                sequencer: vm.addr(SEQUENCER_KEY),
                childChainId: CHILD,
                childChainAddress: address(settlement),
                policyHash: POLICY,
                productionVkHash: verifier.verificationKeyHash(),
                initialParent: gate.lastAcceptedPackage(),
                firstBatch: 3,
                firstServicePeriod: 0,
                turnSeconds: 60,
                nativeRootDraw: true
            })
        );
        assertEq(address(coordinator), predictedCoordinator);
        gate.installCoordinator(coordinator);
        vm.roll(100);
        bytes32 commitment = coordinator.prepareRosterDraw(0);
        vm.roll(105);
        vm.setBlockhash(103, keccak256("future entropy"));
        drawSource.captureDraw(commitment);
        coordinator.recordRosterDraw(0);
        candidateProof = new bytes32[](32);
        bytes32 zero;
        for (uint256 i; i < 32; ++i) {
            candidateProof[i] = zero;
            zero = keccak256(abi.encodePacked(zero, zero));
        }
    }

    function _activate() private {
        gate.activateService();
        sink.relayActivation(verifier.verificationKeyHash(), rosterRoot, 500_000, 800, address(this));
        _deliver();
    }

    function _openPaid(uint64 number) private {
        vm.warp(START);
        vm.chainId(NEVM);
        _buildPackage(number);
        accepted.rosterRoot = rosterRoot;
        bytes32 proofHash = accepted.proofHash;
        accepted.proofHash = bytes32(0);
        vm.prank(vm.addr(SEQUENCER_KEY));
        gate.openPackage(accepted);
        accepted.proofHash = proofHash;
        accepted.wrapper = vm.addr(OPERATOR_KEY);
        accepted.wrapperBeneficiary = BENEFICIARY;
    }

    function _submitPaid() private {
        bytes32 digest = coordinator.packageDigest(accepted);
        gate.submit(
            accepted,
            duties,
            outputs,
            proofData,
            candidate,
            candidateProof,
            _sign(SEQUENCER_KEY, digest),
            _sign(OPERATOR_KEY, digest)
        );
        _relayAccepted(false);
    }

    function _serviceProof(uint64 number) private {
        _openPaid(number);
        _submitPaid();
    }

    function testLateReceiptRetriesSameEndorsedPackage() public {
        _qualify();
        _prepareRosterAndDraw();
        _activate();
        _openPaid(3);
        bytes32 id = duties[0].receiptId;
        bytes memory lookup = abi.encodeCall(ISyscoinProofIndex.receipt, (id));
        vm.mockCall(address(0x67), lookup, abi.encode(bytes32(0)));
        bytes32 digest = coordinator.packageDigest(accepted);
        bytes memory sequencer = _sign(SEQUENCER_KEY, digest);
        bytes memory endorser = _sign(OPERATOR_KEY, digest);
        bytes32 message =
            keccak256(abi.encode(gate.ACCEPTED_DOMAIN(), ZkSysServiceTypesV1.hashPackage(accepted), false));
        vm.expectRevert(InvalidProof.selector);
        gate.submit(accepted, duties, outputs, proofData, candidate, candidateProof, sequencer, endorser);
        assertEq(settlement.getTotalBatchesVerified(), 2);
        assertEq(coordinator.nextBatch(), 3);
        assertFalse(sink.messages(message));
        vm.mockCall(address(0x67), lookup, abi.encode(id));
        gate.submit(accepted, duties, outputs, proofData, candidate, candidateProof, sequencer, endorser);
        assertTrue(sink.messages(message));
        _relayAccepted(false);
        assertEq(service.assessedSuccesses(vm.addr(ALICE_KEY), 0), 1);
    }

    function testIndependentEndorsementPrecedesPublication() public {
        _qualify();
        _prepareRosterAndDraw();
        _activate();
        _openPaid(3);
        bytes memory seqSig = _sign(SEQUENCER_KEY, coordinator.packageDigest(accepted));
        vm.expectRevert(ZkSysWrapperCoordinatorV1.InvalidSignature.selector);
        gate.submit(accepted, duties, outputs, proofData, candidate, candidateProof, seqSig, seqSig);
        assertEq(settlement.getTotalBatchesVerified(), 2);
        _submitPaid();
        assertEq(service.assessedSuccesses(vm.addr(ALICE_KEY), 0), 1);
    }

    function testNativeSettlementToQualifiedSeniorClaim() public {
        _qualify();
        _prepareRosterAndDraw();
        _activate();
        _serviceProof(3);
        _serviceProof(4);
        assertEq(settlement.getTotalBatchesVerified(), 4);
        assertEq(coordinator.nextBatch(), 5);
        assertEq(service.assessedSuccesses(vm.addr(ALICE_KEY), 0), 2);
        assertEq(service.assessedSuccesses(vm.addr(BOB_KEY), 0), 0);
        assertEq(issuer.currentRewardDenominator(), 235_000 ether);
        assertEq(issuer.currentRewardWeight(vm.addr(BOB_KEY)), 100_000 ether);
        vm.warp(START + PERIOD + 100);
        issuer.checkpointServicePeriods(2);
        uint256[] memory periods = new uint256[](1);
        periods[0] = 0;
        vm.prank(vm.addr(ALICE_KEY));
        uint256 bonus = issuer.claimServiceRewards(periods, BENEFICIARY);
        emit log_named_uint("bonus wei", bonus);
        emit log_named_address("payout beneficiary", BENEFICIARY);
        assertEq(bonus, 17137860682016904692509);
        assertEq(token.balanceOf(BENEFICIARY), bonus);
        vm.prank(vm.addr(BOB_KEY));
        uint256 passive = issuer.claim(vm.addr(BOB_KEY));
        assertGt(passive, bonus);
        assertEq(service.serviceFactorBps(vm.addr(ALICE_KEY), 0), 10_000);
        assertEq(service.serviceFactorBps(vm.addr(BOB_KEY), 0), 0);
    }
}
