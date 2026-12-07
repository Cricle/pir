<script setup lang="ts">
import HeroSection from '@/components/home/HeroSection.vue'
import Versus from '@/components/home/Versus.vue'
import PerfCompare from '@/components/home/PerfCompare.vue'
import VerifyFlow from '@/components/home/VerifyFlow.vue'
import Quickstart from '@/components/home/Quickstart.vue'
import InstallSection from '@/components/home/InstallSection.vue'

/**
 * The landing page makes one claim and proves it, then stops.
 *
 *   1. what is it, and how do I get it          (Hero — install, above the fold)
 *   2. why this instead of pi                   (Versus — six rows, three numbers)
 *   3. what does it cost to start               (PerfCompare — measured overhead)
 *   4. what does "finished" actually mean       (VerifyFlow — the centrepiece)
 *   5. how do I run it                          (Quickstart — three commands)
 *   6. where do I get the binary                (InstallSection — archives + SDK)
 *
 * The full upstream matrix and the task-cost charts stay on Features: they are
 * reference material. The strip and the overhead chart above are the scannable
 * versions, and the overhead chart says explicitly that it is not task cost.
 */
</script>

<template>
  <div>
    <HeroSection />
    <Versus />
    <PerfCompare />
    <VerifyFlow />
    <Quickstart />
    <InstallSection />
  </div>
</template>
