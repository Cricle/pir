<script setup lang="ts">
import HeroSection from '@/components/home/HeroSection.vue'
import UsageSection from '@/components/home/UsageSection.vue'
import VerifyFlow from '@/components/home/VerifyFlow.vue'
import CommandTable from '@/components/home/CommandTable.vue'
import CompareTable from '@/components/home/CompareTable.vue'
import PerformanceSection from '@/components/home/PerformanceSection.vue'
import InstallSection from '@/components/home/InstallSection.vue'

/**
 * The landing page answers three questions, in this order, and stops.
 *
 *   1. what is it, and how do I get it          (Hero — install, above the fold)
 *   2. how do I use it                          (UsageSection — three real commands)
 *   3. what the third one actually guarantees   (VerifyFlow, following it directly)
 *   4. why would I use it instead of pi         (CompareTable, PerformanceSection)
 *
 * plus the reference list for the commands that did not earn a card.
 *
 * What is deliberately gone: the feature grid, the pillar cards, the provider
 * marquee, the stat strip, and the second install block. Between them they
 * described what the project *is* — build sizes, feature flags, catalog
 * counts — which is repository trivia, not usage. It reads as clutter because
 * a reader who wants to run the thing has to scroll past four sections about
 * how it was compiled.
 */
</script>

<template>
  <div>
    <HeroSection />
    <UsageSection />
    <VerifyFlow />
    <CommandTable />
    <CompareTable />
    <PerformanceSection />
    <InstallSection />
  </div>
</template>
